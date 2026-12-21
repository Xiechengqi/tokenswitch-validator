//! Agent self-upgrade jobs: run `/data/<cli>/upgrade.sh` on the machine that
//! hosts the agent binary and stream the script output back to the admin UI.
//!
//! The output channel is plain polling rather than SSE: upgrade scripts are
//! short-lived and few, so a per-job registry with an accumulated buffer is
//! both race-free and trivially resumable for late-joining browsers.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use axum::extract::{Path, State};
use axum::Json;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

use crate::models::Machine;
use crate::runner::ssh::ssh_script_command;
use crate::web::{audit, ClientIp, WebError, WebState};
use crate::{store, util};
use std::sync::Arc as StdArc;

/// One finished-or-running upgrade execution.
pub(crate) struct UpgradeJob {
    pub agent_name: String,
    pub machine_ip: String,
    pub output: String,
    pub done: bool,
    pub exit_code: Option<i32>,
    pub error: String,
    pub finished_at: i64,
}

pub(crate) type UpgradeJobs = Arc<Mutex<HashMap<String, UpgradeJob>>>;

pub(crate) fn new_registry() -> UpgradeJobs {
    Arc::new(Mutex::new(HashMap::new()))
}

/// `/data/<cli>/bin/<binary>` → `/data/<cli>/upgrade.sh`. The installation
/// convention fixes the layout, so anything else is rejected rather than
/// guessed — running a script from an unexpected location is worse than
/// refusing to upgrade.
pub(crate) fn upgrade_script_path(binary_path: &str) -> Result<String> {
    let path = binary_path.trim();
    let mut parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() < 4 || parts[0] != "data" {
        bail!("二进制路径 {path} 不在 /data/<cli>/bin 安装约定内");
    }
    parts.pop(); // the binary itself
    let bin_dir = parts.pop().unwrap_or_default();
    if bin_dir != "bin" {
        bail!("二进制路径 {path} 不在 /data/<cli>/bin 安装约定内");
    }
    Ok(format!("/{}/upgrade.sh", parts.join("/")))
}

/// Shell script piped into the remote ssh stdin. Presence and executability
/// are checked remotely so the failure output itself is streamable.
fn upgrade_script(script_path: &str) -> String {
    format!(
        "if [ -f {p} ]; then timeout -k 10s 300s bash {p} 2>&1; else echo 'upgrade.sh 不存在于 {p}'; exit 3; fi\n",
        p = crate::runner::ssh::shell_quote(script_path)
    )
}

pub(crate) async fn agent_upgrade_start(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Json<Value>, WebError> {
    let guard = super::service::try_acquire(&state)?;
    let (agent, machine) = state
        .app
        .db(move |conn| {
            let agent = store::get_agent(conn, id)?;
            let machine = store::machine_for_agent(conn, id)?;
            Ok((agent, machine))
        })
        .await?;
    let Some(agent) = agent else {
        return Err(WebError::not_found(format!("Agent #{id} 不存在")));
    };
    let Some(machine) = machine else {
        return Err(WebError::bad_request(format!(
            "Agent「{}」还没有分配到执行机器，无法升级。",
            agent.name
        )));
    };
    let script_path = upgrade_script_path(&agent.binary_path)
        .map_err(|err| WebError::bad_request(format!("{err:#}")))?;

    // One in-flight upgrade per agent: re-starting a hung script is possible
    // after it finishes (or the process restarts).
    let job_id = format!("up-{}-{}", id, uuid::Uuid::new_v4());
    let job = UpgradeJob {
        agent_name: agent.name.clone(),
        machine_ip: machine.ip.clone(),
        output: String::new(),
        done: false,
        exit_code: None,
        error: String::new(),
        finished_at: 0,
    };
    state
        .app
        .upgrade_jobs
        .lock()
        .await
        .insert(job_id.clone(), job);
    audit(
        &state,
        ip,
        "agent_upgrade_started",
        &format!(
            "agent {} upgrade started on {} ({})",
            agent.name, machine.ip, script_path
        ),
    )
    .await;

    let jobs = state.app.upgrade_jobs.clone();
    let app = state.app.clone();
    let job_key = job_id.clone();
    tokio::spawn(async move {
        let _guard = guard;
        run_upgrade_job(jobs, job_key, machine, script_path, app).await;
    });
    Ok(Json(json!({ "job": job_id })))
}

async fn run_upgrade_job(
    jobs: UpgradeJobs,
    job_id: String,
    machine: Machine,
    script_path: String,
    app: StdArc<crate::AppState>,
) {
    let script = upgrade_script(&script_path);
    let mut result = tokio::time::timeout(
        std::time::Duration::from_secs(330),
        run_streaming(&machine, &script, &jobs, &job_id),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("升级超时")));
    let succeeded = matches!(result, Ok(0));
    // A successful upgrade almost certainly changed the binary: rescan the
    // machine so the version column and the embedded matrix revision reflect
    // the new build without operator intervention.
    if succeeded {
        let now = util::now_millis();
        match crate::machines::scan_machine(&machine).await {
            Ok(report) => {
                let scan_json = serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_string());
                let machine_id = machine.id;
                result = app
                    .db(move |conn| {
                        store::update_machine_scan(conn, machine_id, "ok", &scan_json, now)?;
                        crate::machines::apply_scan_to_agents(conn, machine_id, &report, now)
                    })
                    .await
                    .map(|_| 0)
                    .context("升级后保存扫描结果失败");
            }
            Err(err) => {
                result = Err(err.context("升级后扫描失败，请重新扫描确认版本"));
                let machine_id = machine.id;
                let _ = app
                    .db(move |conn| {
                        store::update_machine_scan(conn, machine_id, "error", "{}", now)
                    })
                    .await;
            }
        }
    }
    let mut guard = jobs.lock().await;
    if let Some(job) = guard.get_mut(&job_id) {
        job.done = true;
        job.finished_at = util::now_millis();
        match result {
            Ok(code) => {
                job.exit_code = Some(code);
                if code != 0 {
                    job.error = format!("upgrade.sh 退出码 {code}");
                }
            }
            Err(err) => {
                job.error = format!("执行失败：{err:#}");
            }
        }
    }
    drop(guard);

    // Lazy expiry: drop jobs finished more than ten minutes ago.
    let cutoff = util::now_millis() - 10 * 60 * 1000;
    jobs.lock()
        .await
        .retain(|_, job| !job.done || job.finished_at == 0 || job.finished_at > cutoff);
}

async fn run_streaming(
    machine: &Machine,
    script: &str,
    jobs: &UpgradeJobs,
    job_id: &str,
) -> Result<i32> {
    use tokio::io::AsyncWriteExt;
    let mut child = ssh_script_command(machine)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("spawn ssh for upgrade")?;
    child
        .stdin
        .as_mut()
        .context("ssh stdin")?
        .write_all(script.as_bytes())
        .await?;
    drop(child.stdin.take());

    async fn pump(
        mut reader: impl tokio::io::AsyncRead + Unpin,
        jobs: UpgradeJobs,
        job_id: String,
    ) {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if let Some(job) = jobs.lock().await.get_mut(&job_id) {
                        job.output.push_str(&chunk);
                        // Cap the buffer so a runaway script cannot grow memory
                        // without bound; keep the tail which is what an operator
                        // diagnosing a failure actually needs.
                        if job.output.len() > 512 * 1024 {
                            let keep = job.output.len() - 256 * 1024;
                            let mut start = keep;
                            while !job.output.is_char_boundary(start) {
                                start += 1;
                            }
                            job.output.drain(..start);
                        }
                    }
                }
            }
        }
    }

    let stdout = child.stdout.take().context("ssh stdout")?;
    let stderr = child.stderr.take().context("ssh stderr")?;
    let (status, (), ()) = tokio::join!(
        child.wait(),
        pump(stdout, jobs.clone(), job_id.to_string()),
        pump(stderr, jobs.clone(), job_id.to_string())
    );
    let status = status.context("wait ssh upgrade")?;
    Ok(status.code().unwrap_or(255))
}

pub(crate) async fn agent_upgrade_poll(
    State(state): State<WebState>,
    Path(job_id): Path<String>,
) -> Result<Json<Value>, WebError> {
    let guard = state.app.upgrade_jobs.lock().await;
    let Some(job) = guard.get(&job_id) else {
        return Err(WebError::not_found("升级任务不存在或已过期"));
    };
    Ok(Json(json!({
        "agent": job.agent_name,
        "machine": job.machine_ip,
        "output": job.output,
        "outputHtml": ansi_to_html(&job.output),
        "done": job.done,
        "exitCode": job.exit_code,
        "error": job.error,
    })))
}

// ---------------------------------------------------------------------------
// ANSI SGR rendering
// ---------------------------------------------------------------------------

/// Standard ANSI palette as inline RGB values. Bright variants double for the
/// 90-97/100-107 range; these read acceptably on both light and dark surfaces.
const ANSI_FG: [&str; 8] = [
    "#6b7280", // black -> rendered as gray so it survives dark backgrounds
    "#dc2626", "#16a34a", "#ca8a04", "#2563eb", "#9333ea", "#0891b2", "#e5e7eb",
];
const ANSI_FG_BRIGHT: [&str; 8] = [
    "#9ca3af", "#f87171", "#4ade80", "#facc15", "#60a5fa", "#c084fc", "#22d3ee", "#e5e7eb",
];
const ANSI_BG: [&str; 8] = [
    "#1f2937", "#dc2626", "#16a34a", "#ca8a04", "#2563eb", "#9333ea", "#0891b2", "#e5e7eb",
];
const ANSI_BG_BRIGHT: [&str; 8] = [
    "#4b5563", "#f87171", "#4ade80", "#facc15", "#60a5fa", "#c084fc", "#22d3ee", "#f9fafb",
];

#[derive(Default, Clone, Copy, PartialEq)]
struct SgrState {
    bold: bool,
    fg: Option<&'static str>,
    bg: Option<&'static str>,
}

impl SgrState {
    fn css(self) -> String {
        let mut out = String::new();
        if let Some(fg) = self.fg {
            out.push_str("color:");
            out.push_str(fg);
            out.push(';');
        }
        if let Some(bg) = self.bg {
            out.push_str("background:");
            out.push_str(bg);
            out.push(';');
        }
        if self.bold {
            out.push_str("font-weight:600;");
        }
        out
    }
}

fn apply_sgr(state: &mut SgrState, params: &str) {
    let mut saw_any = false;
    for part in params.split(';') {
        saw_any = true;
        let code: u32 = part.trim().parse().unwrap_or(0);
        match code {
            0 => *state = SgrState::default(),
            1 => state.bold = true,
            22 => state.bold = false,
            30..=37 => state.fg = Some(ANSI_FG[(code - 30) as usize]),
            39 => state.fg = None,
            90..=97 => state.fg = Some(ANSI_FG_BRIGHT[(code - 90) as usize]),
            40..=47 => state.bg = Some(ANSI_BG[(code - 40) as usize]),
            49 => state.bg = None,
            100..=107 => state.bg = Some(ANSI_BG_BRIGHT[(code - 100) as usize]),
            _ => {}
        }
    }
    // ESC[m with no parameter list is a reset too.
    if !saw_any {
        *state = SgrState::default();
    }
}

fn push_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

/// Render a terminal output capture into HTML, translating SGR color/highlight
/// sequences into styled spans and dropping other control sequences. The input
/// may end mid-sequence while a job is still streaming; the incomplete tail is
/// discarded and self-heals on the next poll once the rest of the bytes land.
pub(crate) fn ansi_to_html(input: &str) -> String {
    let mut html = String::with_capacity(input.len() + input.len() / 3);
    let mut state = SgrState::default();
    let mut span_open = false;
    let mut rest = input;

    while !rest.is_empty() {
        match rest.find('\x1b') {
            // Plain text up to the next escape (or the end) is HTML-escaped and
            // emitted, wrapped in a span when a style is active.
            None => {
                if state != SgrState::default() && !span_open {
                    html.push_str("<span style=\"");
                    html.push_str(&state.css());
                    html.push_str("\">");
                    span_open = true;
                }
                push_escaped(&mut html, rest);
                rest = "";
            }
            Some(0) => {
                let bytes = rest.as_bytes();
                if bytes.len() < 2 {
                    break; // trailing lone ESC in a still-growing buffer
                }
                if bytes[1] != b'[' {
                    rest = &rest[1..]; // unknown escape: drop the ESC byte
                    continue;
                }
                // Scan for the CSI final byte (0x40..=0x7e).
                let mut end = None;
                for (idx, byte) in rest[2..].bytes().enumerate() {
                    if (0x40..=0x7e).contains(&byte) {
                        end = Some(2 + idx);
                        break;
                    }
                }
                let Some(end) = end else {
                    break; // incomplete sequence at the buffer tail
                };
                if rest.as_bytes()[end] == b'm' {
                    if span_open {
                        html.push_str("</span>");
                        span_open = false;
                    }
                    apply_sgr(&mut state, &rest[2..end]);
                }
                // Non-SGR sequences (cursor moves, erases) are dropped: this is
                // a log view, not a terminal emulator.
                rest = &rest[end + 1..];
            }
            Some(pos) => {
                if state != SgrState::default() && !span_open {
                    html.push_str("<span style=\"");
                    html.push_str(&state.css());
                    html.push_str("\">");
                    span_open = true;
                }
                push_escaped(&mut html, &rest[..pos]);
                rest = &rest[pos..];
            }
        }
    }
    if span_open {
        html.push_str("</span>");
    }
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_highlights_render_as_styled_spans() {
        // The upgrade script's signature banner: blue background + white text.
        let html = ansi_to_html("\x1b[44;37m[2026-12-21 11:55:53]\x1b[0m Location: China");
        assert!(
            html.contains("background:#2563eb") && html.contains("color:#e5e7eb"),
            "44;37 becomes blue background with bright white text: {html}"
        );
        assert!(html.contains("[2026-12-21 11:55:53]"));
        // After the reset the trailing text carries no span.
        assert!(
            html.ends_with("</span> Location: China"),
            "reset closes: {html}"
        );
    }

    #[test]
    fn ansi_yellow_foreground_and_bold() {
        let html = ansi_to_html("\x1b[33mclaude version: v2.1.353\x1b[0m");
        assert!(html.contains("color:#ca8a04"), "33 = yellow: {html}");
        let bold = ansi_to_html("\x1b[1;31merr\x1b[0m");
        assert!(
            bold.contains("font-weight:600") && bold.contains("color:#dc2626"),
            "{bold}"
        );
    }

    #[test]
    fn ansi_escapes_html_and_drops_non_sgr() {
        let html = ansi_to_html("<script>&\x1b[2Jdone");
        assert!(html.contains("&lt;script&gt;&amp;"), "html escaped: {html}");
        assert!(!html.contains("\x1b"), "no raw escapes");
        assert!(html.ends_with("done"), "erase-display sequence dropped");
    }

    #[test]
    fn ansi_truncated_tail_is_dropped_and_heals() {
        let partial = ansi_to_html("\x1b[44;3");
        assert_eq!(partial, "", "incomplete sequence renders nothing yet");
        let html = ansi_to_html("\x1b[31mred");
        assert!(html.contains("red"));
    }

    #[test]
    fn script_path_follows_the_installation_convention() {
        assert_eq!(
            upgrade_script_path("/data/codex/bin/codex").unwrap(),
            "/data/codex/upgrade.sh"
        );
        assert_eq!(
            upgrade_script_path("/data/claude/bin/claude").unwrap(),
            "/data/claude/upgrade.sh"
        );
        assert!(upgrade_script_path("/usr/local/bin/codex").is_err());
        assert!(upgrade_script_path("/data/codex/codex").is_err());
        assert!(upgrade_script_path("").is_err());
    }
}
