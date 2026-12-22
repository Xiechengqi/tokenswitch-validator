//! Router reconciliation (PLAN §6.13): verify that inference traffic attributed
//! to a cell run actually appears in the Router's share request logs.
//!
//! Log sync from Client to Router retries with exponential backoff up to ~300s
//! plus jitter, so a miss is never terminal on first sight: the reconciler
//! rechecks at 30s/1m/2m/5m/10m and only concludes `not_found` after 30 minutes.

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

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
    pub protocol: String,
    pub request_ids: HashMap<String, Option<(i64, i64)>>,
    pub windows: Vec<(i64, i64)>,
    pub overlapping: bool,
}

impl ReconcileJob {
    pub(crate) fn add_anchor(&mut self, id: String, window: (i64, i64)) {
        // A repeated ID in separate scenarios is ambiguous.
        self.request_ids
            .entry(id)
            .and_modify(|old| {
                if *old != Some(window) {
                    *old = None;
                }
            })
            .or_insert(Some(window));
    }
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

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct LogsResponse {
    logs: Vec<LogEntry>,
    items: Vec<LogEntry>,
    #[serde(alias = "cursor", alias = "next_cursor")]
    next_cursor: Option<String>,
    has_more: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct LogEntry {
    #[serde(alias = "request_id")]
    request_id: String,
    #[serde(alias = "share_id")]
    share_id: String,
    #[serde(alias = "app_type")]
    app_type: String,
    operation: String,
    #[serde(alias = "started_at_ms")]
    started_at_ms: Option<i64>,
    #[serde(alias = "is_health_check")]
    is_health_check: bool,
    #[serde(alias = "client_family")]
    client_family: Option<String>,
    #[serde(alias = "client_version")]
    client_version: Option<String>,
    #[serde(alias = "agent_key")]
    agent_key: Option<String>,
    #[serde(alias = "status", alias = "status_code")]
    status_code: Option<u16>,
    #[serde(
        rename = "errorMessage",
        alias = "error_message",
        deserialize_with = "zen_429_hint"
    )]
    zen_hint: Option<ZenLimit>,
    #[serde(alias = "request_kind")]
    request_kind: String,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ZenLimit {
    Gate,
    Cooldown,
}

impl ZenLimit {
    fn hint(self) -> &'static str {
        match self {
            Self::Gate => {
                "Zen 免费通道要求此类请求在 OpenCode 中使用（HTTP 429，free_lane_gate）。"
            }
            Self::Cooldown => {
                "Zen 本地冷却中，本次未发送上游生成请求（HTTP 429，local_cooldown）。"
            }
        }
    }
}

// Codex reports only an HTTP status and request ID after retries. Project
// the authorized Router error to a fixed diagnostic, never store raw text.
fn zen_429_hint<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ZenLimit>, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?.unwrap_or_default();
    let message = text
        .strip_prefix("[CC_RETRY_AFTER_SECONDS=")
        .and_then(|s| s.split_once(']'))
        .filter(|(n, _)| n.parse::<u64>().is_ok())
        .map_or(text.as_str(), |(_, message)| message);
    Ok(
        if message.starts_with("OpenCode Zen upstream request_gate: HTTP 429;")
            && message
                .split("; ")
                .any(|field| field == "category=free_lane_gate")
        {
            Some(ZenLimit::Gate)
        } else if message
            .starts_with("OpenCode Zen public lane is cooling down; category=local_cooldown;")
        {
            Some(ZenLimit::Cooldown)
        } else {
            None
        },
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Confirmation {
    pub request_id: String,
    pub status: u16,
    pub hint: Option<&'static str>,
}

fn eligible(entry: &LogEntry, job: &ReconcileJob) -> bool {
    let (app, operation) = match job.protocol.as_str() {
        "messages" => ("claude", "messages"),
        "responses" => ("codex", "responses"),
        "chat" => ("codex", "chat_completions"),
        "generate_content" => ("gemini", "gemini_generate_content"),
        _ => return false,
    };
    !entry.is_health_check
        && !entry.request_id.is_empty()
        && matches!(
            entry.request_kind.as_str(),
            "text" | "inference" | "generate"
        )
        && entry.share_id == job.share_id
        && entry.app_type == app
        && entry.operation == operation
        && entry.started_at_ms.is_some_and(|at| {
            at >= job.started_at
                && at <= job.finished_at
                && job
                    .windows
                    .iter()
                    .any(|(from, to)| (*from..=*to).contains(&at))
        })
}

/// Normalize a client version for comparison: strip leading `v` and build metadata.
pub fn normalize_version(v: &str) -> String {
    let v = v.trim().trim_start_matches('v');
    v.split('+').next().unwrap_or(v).to_string()
}

/// Request IDs from terminal events or tap are anchors, not a count of
/// transport retries. Never assign anonymous retries to overlapping runs.
fn judge(entries: &[LogEntry], job: &ReconcileJob) -> ReconcileVerdict {
    if job.windows.is_empty() {
        return ReconcileVerdict::Skipped {
            reason: "no CLI process started".into(),
        };
    }
    let mut matches = HashMap::new();
    for entry in entries.iter().filter(|e| eligible(e, job)) {
        let Some(at) = entry.started_at_ms else {
            continue;
        };
        let anchor = job.request_ids.get(&entry.request_id);
        if anchor
            .is_some_and(|window| !window.is_some_and(|(start, end)| (start..=end).contains(&at)))
        {
            return ReconcileVerdict::Pending;
        }
        let exact = anchor.is_some();
        if !exact
            && (job.overlapping
                || job.client_family.is_empty()
                || job.client_version.is_empty()
                || job.router_agent_key.is_empty())
        {
            continue;
        }
        let mut fields = Vec::new();
        for (key, expected, observed) in [
            (
                "client_family",
                job.client_family.as_str(),
                entry.client_family.as_deref(),
            ),
            (
                "client_version",
                job.client_version.as_str(),
                entry.client_version.as_deref(),
            ),
            (
                "agent_key",
                job.router_agent_key.as_str(),
                entry.agent_key.as_deref(),
            ),
        ] {
            let Some(value) = observed.filter(|v| !v.is_empty()) else {
                if !exact {
                    fields.push(key.to_owned());
                }
                continue;
            };
            if !expected.is_empty()
                && (if key == "client_version" {
                    normalize_version(value) != normalize_version(expected)
                } else {
                    value != expected
                })
            {
                fields.push(key.to_owned());
            }
        }
        if !fields.is_empty() {
            if exact {
                return ReconcileVerdict::Mismatch { fields };
            }
            continue;
        }
        let receipt = (at, entry.status_code, entry.zen_hint);
        if matches
            .insert(&entry.request_id, receipt)
            .is_some_and(|old| old != receipt)
        {
            return ReconcileVerdict::Pending;
        }
    }
    // A delayed upload can cover only the first scenario. Require evidence
    // in every attempted scenario before finalizing the cell.
    if job.request_ids.keys().any(|id| !matches.contains_key(id))
        || job
            .windows
            .iter()
            .any(|(from, to)| !matches.values().any(|(at, ..)| (*from..=*to).contains(at)))
    {
        return ReconcileVerdict::Pending;
    }
    ReconcileVerdict::Matched {
        request_count: matches.len() as u32,
    }
}

/// One remote query round. Returns the entries seen in the window.
async fn query_logs(client: &reqwest::Client, job: &ReconcileJob) -> Result<Vec<LogEntry>> {
    let from = job.started_at / 1000;
    let until = (job.finished_at / 1000) + 1;
    let mut url = reqwest::Url::parse(&job.router_url)?;
    anyhow::ensure!(
        !matches!(job.share_id.as_str(), "" | "." | ".."),
        "invalid Share"
    );
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid Router URL"))?
        .pop_if_empty()
        .extend(["v1", "shares", &job.share_id, "request-logs"]);
    let mut entries = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    for _ in 0..20 {
        let mut req = client
            .get(url.clone())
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
        match page.next_cursor.filter(|c| !c.is_empty()) {
            Some(c) if seen.insert(c.clone()) => cursor = Some(c),
            None if !page.has_more => return Ok(entries),
            _ => anyhow::bail!("incomplete or repeated request-log cursor"),
        }
    }
    anyhow::bail!("request-log page budget exceeded")
}

/// Persist a terminal or pending verdict, bumping the environment revision.
fn persist_verdict(
    conn: &Connection,
    job: &ReconcileJob,
    verdict: &ReconcileVerdict,
    confirmations: &[Confirmation],
    now: i64,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let mut detail = verdict.detail();
    if let ReconcileVerdict::Matched { request_count } = verdict {
        if job.request_ids.is_empty() {
            detail.push_str(" · 时间窗与客户端身份推断");
        } else if *request_count as usize > job.request_ids.len() {
            detail.push_str(" · 请求 ID 与时间窗混合证据");
        } else {
            detail.push_str(" · 精确请求 ID");
        }
    }
    for receipt in confirmations {
        tx.execute("UPDATE http_exchanges SET receipt_status=?1 WHERE request_id=?2 AND scenario_result_id IN (SELECT id FROM scenario_results WHERE cell_result_id=?3)",rusqlite::params![receipt.status,receipt.request_id,job.cell_result_id])?;
        if receipt.status < 400 {
            continue;
        }
        let updated = tx.execute("UPDATE scenario_results SET router_http_status=?1 WHERE cell_result_id=?2 AND terminal_request_id=?3", rusqlite::params![receipt.status, job.cell_result_id, receipt.request_id])?;
        if let Some(hint) = receipt
            .hint
            .filter(|hint| updated == 1 && !detail.contains(*hint))
        {
            detail.push_str(" · ");
            detail.push_str(hint);
        }
    }
    let retry_at = next_recheck_delay_secs(job, now / 1000).map(|seconds| now + seconds * 1000);
    tx.execute(
        "UPDATE cell_results SET reconcile_status = ?2, reconcile_detail = ?3,
            reconcile_attempts=reconcile_attempts+1, reconcile_after_ms=?4 WHERE id = ?1",
        rusqlite::params![
            job.cell_result_id,
            verdict.status(),
            detail,
            retry_at
                .unwrap_or(now)
                .min(job.finished_at + NOT_FOUND_AFTER_SECS * 1000)
        ],
    )?;
    let strength = match verdict {
        ReconcileVerdict::Matched { .. } if job.request_ids.is_empty() => "window",
        ReconcileVerdict::Matched { request_count }
            if *request_count as usize > job.request_ids.len() =>
        {
            "mixed"
        }
        ReconcileVerdict::Matched { .. } => "exact",
        ReconcileVerdict::Mismatch { .. } => "conflict",
        _ => "unknown",
    };
    tx.execute(
        "UPDATE ops_jobs SET version=version+1,updated=?1,receipt_match=?3
        WHERE run_id=(SELECT run_id FROM cell_results WHERE id=?2)",
        rusqlite::params![now, job.cell_result_id, strength],
    )?;
    tx.execute("UPDATE environments SET revision = revision + 1 WHERE id = ?1 AND EXISTS(SELECT 1 FROM cell_results WHERE id=?2 AND purpose='matrix')",
        [job.environment_id,job.cell_result_id],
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

// ---------------------------------------------------------------------------
// Background worker: the database is the queue.
// ---------------------------------------------------------------------------

use std::sync::Arc;
use std::time::Duration;

/// Load cell results that need a reconciliation attempt right now.
/// A row qualifies when it finished, has a share target, and its status is
/// empty (never tried) or `pending` with the next recheck due.
pub fn due_jobs(conn: &Connection, now: i64) -> Result<Vec<ReconcileJob>> {
    load_jobs(conn, now, None)
}

/// A single completed legacy run selected in the admin drawer. Reading its
/// evidence must never requeue it or change its original reconciliation.
pub(crate) fn historical_job(conn: &Connection, cell_id: i64) -> Result<Option<ReconcileJob>> {
    Ok(load_jobs(conn, crate::util::now_millis(), Some(cell_id))?.pop())
}

fn load_jobs(conn: &Connection, now: i64, historical: Option<i64>) -> Result<Vec<ReconcileJob>> {
    let mut stmt = conn.prepare(
        "SELECT cr.id, cr.environment_id, cr.share_id, e.router_url, e.read_token,
                coalesce(nullif(cr.tested_family,''),a.client_family), cr.agent_version, coalesce(nullif(cr.tested_agent_key,''),a.router_agent_key), cr.started_at, cr.finished_at, cr.protocol,
                EXISTS(SELECT 1 FROM cell_results other WHERE other.id!=cr.id
                AND other.environment_id=cr.environment_id AND other.share_id=cr.share_id
                AND other.protocol=cr.protocol AND other.started_at<=cr.finished_at
                AND (other.finished_at IS NULL OR other.finished_at>=cr.started_at)),
                cr.reconcile_attempts
         FROM cell_results cr
         JOIN environments e ON e.id = cr.environment_id
         JOIN agents a ON a.id = cr.agent_id
         WHERE cr.finished_at IS NOT NULL
           AND cr.share_id != ''
           AND e.read_token != ''
           AND e.router_url != ''
           AND ((?3 IS NULL AND cr.reconcile_status IN ('', 'pending')
                 AND cr.finished_at <= ?1 AND cr.reconcile_after_ms <= ?2)
             OR (cr.id=?3 AND cr.judgement_version=1))
         ORDER BY cr.id DESC
         LIMIT 50",
    )?;
    let rows = stmt.query_map(rusqlite::params![now - 20_000, now, historical], |row| {
        Ok(ReconcileJob {
            cell_result_id: row.get(0)?,
            environment_id: row.get(1)?,
            share_id: row.get(2)?,
            router_url: row.get(3)?,
            read_token: row.get(4)?,
            client_family: row.get(5)?,
            client_version: row.get::<_, String>(6)?,
            router_agent_key: row.get(7)?,
            started_at: row.get::<_, Option<i64>>(8)?.unwrap_or(0),
            finished_at: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
            first_attempt_at: row.get(9)?,
            attempts: row.get(12)?,
            protocol: row.get(10)?,
            request_ids: HashMap::new(),
            overlapping: row.get(11)?,
            windows: Vec::new(),
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        let mut job = row?;
        let mut stmt = conn.prepare(
            "SELECT s.created_at,COALESCE(s.finished_at,s.created_at+s.duration_ms),s.terminal_request_id,h.request_id
             FROM scenario_results s LEFT JOIN http_exchanges h ON s.id=h.scenario_result_id AND h.method='POST'
             AND (h.path LIKE '%/messages' OR h.path LIKE '%/responses' OR h.path LIKE '%/chat/completions'
                  OR h.path LIKE '%:generateContent' OR h.path LIKE '%:streamGenerateContent')
             JOIN cell_results c ON s.cell_result_id=c.id
             WHERE s.cell_result_id=?1 AND s.attempts>0 AND (c.judgement_version=1 OR s.process_count>0)",
        )?;
        let mut details = stmt.query([job.cell_result_id])?;
        while let Some(entry) = details.next()? {
            let Some(end) = entry.get::<_, Option<i64>>(1)? else {
                continue;
            };
            let window = (entry.get(0)?, end);
            if !job.windows.contains(&window) {
                job.windows.push(window);
            }
            for index in [2, 3] {
                if let Some(id) = entry
                    .get::<_, Option<String>>(index)?
                    .filter(|id| !id.is_empty())
                {
                    job.add_anchor(id, window);
                }
            }
        }
        out.push(job);
    }
    out.retain(|job| job.started_at > 0 && job.finished_at >= job.started_at);
    Ok(out)
}

/// Resolve HTTP failures only for exact, unambiguous request IDs. This
/// step does no writes and never holds the SQLite lock across HTTP.
pub(crate) async fn review_logs(
    client: &reqwest::Client,
    job: &ReconcileJob,
) -> Result<(ReconcileVerdict, Vec<Confirmation>)> {
    if job.windows.is_empty() {
        return Ok((judge(&[], job), Vec::new()));
    }
    let entries = query_logs(client, job).await?;
    let verdict = judge(&entries, job);
    let mut confirmations = Vec::new();
    if matches!(verdict, ReconcileVerdict::Matched { .. }) {
        for e in entries
            .iter()
            .filter(|e| eligible(e, job) && job.request_ids.contains_key(&e.request_id))
        {
            if let Some(status @ 100..=599) = e.status_code {
                confirmations.push(Confirmation {
                    request_id: e.request_id.clone(),
                    status,
                    hint: e.zen_hint.filter(|_| status == 429).map(ZenLimit::hint),
                });
            }
        }
    }
    Ok((verdict, confirmations))
}

/// Run one reconciliation pass over all due jobs.
pub async fn run_once(db: &Arc<crate::db::Db>, client: &reqwest::Client) -> Result<usize> {
    let now = crate::util::now_millis();
    let jobs = db.with(|conn| due_jobs(conn, now))?;
    let mut processed = 0;
    for job in jobs {
        let (mut verdict, confirmations) = review_logs(client, &job)
            .await
            .unwrap_or_else(|_| (ReconcileVerdict::Pending, Vec::new()));
        let now = crate::util::now_millis();
        if verdict == ReconcileVerdict::Pending
            && next_recheck_delay_secs(&job, now / 1000).is_none()
        {
            verdict = ReconcileVerdict::NotFound;
        }
        db.with(|conn| persist_verdict(conn, &job, &verdict, &confirmations, now))?;
        processed += 1;
    }
    Ok(processed)
}

/// Keep the Router read credential on the configured origin.
pub(crate) fn log_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("tokenswitch-validator/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?)
}

pub fn spawn_worker(
    db: Arc<crate::db::Db>,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(client) = log_client() else {
            tracing::error!("could not initialize Router reconciliation client");
            return;
        };
        loop {
            if *cancel.borrow() {
                return;
            }
            let db2 = db.clone();
            let client2 = client.clone();
            if let Err(error) = run_once(&db2, &client2).await {
                tracing::warn!(error = %error, "reconcile pass failed");
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = cancel.changed() => {
                    if *cancel.borrow() {
                        return;
                    }
                }
            }
        }
    })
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
            protocol: "responses".into(),
            request_ids: HashMap::from([("r".into(), Some((1000, 2000)))]),
            overlapping: false,
            windows: vec![(1000, 2000)],
        }
    }

    fn entry(family: &str, version: &str, agent: &str) -> LogEntry {
        LogEntry {
            request_id: "r".into(),
            share_id: "share-x".into(),
            app_type: "codex".into(),
            operation: "responses".into(),
            started_at_ms: Some(1500),
            is_health_check: false,
            client_family: Some(family.into()),
            client_version: Some(version.into()),
            agent_key: Some(agent.into()),
            status_code: Some(200),
            zen_hint: None,
            request_kind: "inference".into(),
        }
    }

    #[test]
    fn zen_gate_confirmation_exposes_only_the_class_and_rejects_conflicting_duplicates() {
        let text = "[CC_RETRY_AFTER_SECONDS=4366]OpenCode Zen upstream request_gate: HTTP 429; request_id=private; category=free_lane_gate";
        let log: LogEntry =
            serde_json::from_value(serde_json::json!({"errorMessage":text})).unwrap();
        assert!(log.zen_hint.unwrap().hint().contains("free_lane_gate"));
        assert!(!format!("{log:?}").contains("private"));
        let mut a = entry("pi", "1.7.0", "pi");
        a.status_code = Some(429);
        let mut b = entry("pi", "1.7.0", "pi");
        b.status_code = Some(429);
        b.zen_hint = log.zen_hint;
        assert_eq!(judge(&[a, b], &job()), ReconcileVerdict::Pending);
        for text in [
            "HTTP 429",
            "unrelated; category=free_lane_gate",
            "OpenCode Zen upstream rate_limit: HTTP 429; category=free_usage_limit",
        ] {
            let log: LogEntry =
                serde_json::from_value(serde_json::json!({"errorMessage":text})).unwrap();
            assert!(log.zen_hint.is_none());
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
        assert!(matches!(
            judge(&entries, &job()),
            ReconcileVerdict::Matched { .. }
        ));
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
    fn router_pages_are_scoped_deduplicated_and_anchored() {
        let mut entries = Vec::new();
        for i in 0..28 {
            let codex = i < 4;
            let page: LogsResponse = serde_json::from_value(serde_json::json!({
                "nextCursor":"next","hasMore":true,"logs":[{
                    "requestId":format!("r-{i}"),"requestKind":"text","shareId":"share-x","startedAtMs":1500,
                    "appType":if codex{"codex"}else{"claude"},
                    "operation":if codex{"responses"}else{"messages"},
                    "clientFamily":if codex{"codex"}else{"claude-code"},
                    "clientVersion":if codex{"0.169.0"}else{"2.1.329"},
                    "agentKey":if codex{"codex"}else{"claude-code"},"statusCode":400
                }]
            }))
            .unwrap();
            assert_eq!(page.next_cursor.as_deref(), Some("next"));
            entries.extend(page.logs);
        }
        entries.reverse();
        for (family, protocol, version, id, count) in [
            ("codex", "responses", "0.169.0", "r-0", 4),
            ("claude-code", "messages", "2.1.329", "r-6", 24),
        ] {
            let mut j = job();
            j.protocol = protocol.into();
            j.client_family = family.into();
            j.router_agent_key = family.into();
            j.client_version = version.into();
            j.request_ids = HashMap::from([(id.into(), Some((1000, 2000)))]);
            assert_eq!(
                judge(&entries, &j),
                ReconcileVerdict::Matched {
                    request_count: count
                }
            );
            j.overlapping = true;
            assert_eq!(
                judge(&entries, &j),
                ReconcileVerdict::Matched { request_count: 1 }
            );
            j.request_ids.clear();
            assert_eq!(judge(&entries, &j), ReconcileVerdict::Pending);
            j.overlapping = false;
            j.windows = vec![(1600, 1700)];
            assert_eq!(judge(&entries, &j), ReconcileVerdict::Pending);
        }
        let e = || entry("pi", "1.7.0", "pi");
        assert_eq!(
            judge(&[e(), e()], &job()),
            ReconcileVerdict::Matched { request_count: 1 }
        );
        assert_eq!(
            judge(
                &[LogEntry {
                    is_health_check: true,
                    ..e()
                }],
                &job()
            ),
            ReconcileVerdict::Pending
        );
        assert_eq!(
            judge(
                &[
                    LogEntry {
                        status_code: Some(429),
                        ..e()
                    },
                    e()
                ],
                &job()
            ),
            ReconcileVerdict::Pending
        );
    }

    #[test]
    fn every_attempted_window_must_have_consistent_evidence() {
        let mut j = job();
        let first = || entry("pi", "1.7.0", "pi");
        let next = || LogEntry {
            request_id: "r2".into(),
            started_at_ms: Some(1800),
            ..first()
        };
        j.windows = vec![(1000, 1600), (1700, 2000)];
        j.request_ids.insert("r".into(), Some(j.windows[0]));
        assert_eq!(judge(&[first()], &j), ReconcileVerdict::Pending);
        assert_eq!(
            judge(&[next(), first()], &j),
            ReconcileVerdict::Matched { request_count: 2 }
        );
        j.request_ids.insert("r".into(), Some(j.windows[1]));
        assert_eq!(judge(&[first(), next()], &j), ReconcileVerdict::Pending);
        j.windows.clear();
        assert!(matches!(
            judge(&[first()], &j),
            ReconcileVerdict::Skipped { .. }
        ));
    }

    #[tokio::test]
    async fn reconcile_reads_router_pages_and_skips_preflight_without_mutating_the_verdict() {
        use axum::{extract::Query, routing::get, Json, Router};
        let db = Arc::new(crate::db::Db::open_memory().unwrap());
        let start = crate::util::now_millis() - 50_000;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let endpoint = Router::new().route(
            "/v1/shares/s/request-logs",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q["from"], (start / 1000).to_string());
                let receipt = |id: &str| {
                    serde_json::json!({"shareId":"s","appType":"codex","operation":"responses",
                "requestId":id,"startedAtMs":start+500,"statusCode":400,"requestKind":"text",
                "clientFamily":"codex","clientVersion":"0.169.0","agentKey":"codex"})
                };
                match q.get("cursor").map(String::as_str) {
                    None => Json(serde_json::json!({"logs":[receipt("retry")],"hasMore":true,"nextCursor":"a+b"})),
                    Some("a+b") => Json(serde_json::json!({"logs":[receipt("retry"),receipt("terminal")],"hasMore":false,"nextCursor":""})),
                    other => panic!("unexpected cursor {other:?}"),
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        db.with(|conn| {
            conn.execute("INSERT INTO environments(slug,name,router_url,read_token,created_at,updated_at) VALUES ('e','e',?1,'fixture',0,0)", [url])?;
            conn.execute_batch(
                "
                INSERT INTO agents(key,name,client_family,router_agent_key,protocol,binary_path,args_template,output_format,created_at,updated_at)
                VALUES ('a','a','codex','codex','responses','/bin/true','','codex_jsonl',0,0);
                INSERT INTO providers(key,name,created_at,updated_at) VALUES ('p','p',0,0);
                INSERT INTO runs(environment_id,scope,scenarios,trigger,status,created_at) VALUES (1,'','','manual','done',0);",
            )?;
            for (id, when, attempts, terminal) in [(1, start, 1, "terminal"), (2, start + 3000, 0, "")] {
                conn.execute(
                    "INSERT INTO cell_results(id,run_id,environment_id,agent_id,provider_id,share_id,agent_version,protocol,status,started_at,finished_at,created_at,judgement_version)
                    VALUES (?1,1,1,1,1,'s','0.169.0','responses','error',?2,?2+2000,?2,2)",
                    [id, when],
                )?;
                conn.execute(
                    "INSERT INTO scenario_results(cell_result_id,scenario,status,reason_code,created_at,finished_at,attempts,process_count,terminal_request_id)
                    VALUES (?1,'basic','error','agent_error',?2,?2+1500,?3,?3,?4)",
                    rusqlite::params![id, when, attempts, terminal],
                )?;
            }
            conn.execute("INSERT INTO http_exchanges(scenario_result_id,seq,method,path,request_id,started_at) VALUES(1,1,'GET','/v1/models','catalog',?1)", [start])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(run_once(&db, &reqwest::Client::new()).await.unwrap(), 2);
        db.with(|conn| {
            let saved: (String, String, u16) = conn.query_row("SELECT reconcile_detail,reason_code,router_http_status FROM cell_results c JOIN scenario_results s ON c.id=s.cell_result_id WHERE c.id=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            assert!(saved.0.starts_with("matched 2 requests · ")); assert_eq!((saved.1,saved.2),("agent_error".into(),400));
            assert_eq!(conn.query_row("SELECT reconcile_status FROM cell_results WHERE id=2", [], |r| r.get::<_, String>(0))?, "skipped");
            assert!(historical_job(conn, 1)?.is_none());
            conn.execute("UPDATE cell_results SET judgement_version=1,reconcile_detail='matched 13 requests' WHERE id=1", [])?;
            conn.execute("UPDATE scenario_results SET terminal_request_id='',router_http_status=NULL,process_count=0 WHERE cell_result_id=1", [])?;
            Ok(())
        })
        .unwrap();
        let mut job = db.with(|conn| historical_job(conn, 1)).unwrap().unwrap();
        job.add_anchor("terminal".into(), job.windows[0]);
        let (verdict, confirmed) = review_logs(&log_client().unwrap(), &job).await.unwrap();
        assert_eq!(verdict, ReconcileVerdict::Matched { request_count: 2 });
        assert_eq!(
            confirmed,
            vec![Confirmation {
                request_id: "terminal".into(),
                status: 400,
                hint: None
            }]
        );
        db.with(|conn| {
            let old: (String, Option<u16>) = conn.query_row(
                "SELECT reconcile_detail,router_http_status FROM cell_results c JOIN scenario_results s ON c.id=s.cell_result_id WHERE c.id=1",
                [], |r| Ok((r.get(0)?,r.get(1)?)),
            )?;
            assert_eq!(old, ("matched 13 requests".to_string(), None));
            Ok(())
        }).unwrap();
        server.abort();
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
