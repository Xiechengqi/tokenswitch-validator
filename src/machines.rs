//! SSH machine scanning and agent auto-discovery (M2).
//!
//! Machines intentionally expose one operator input: an IP address. SSH uses
//! the machine-local key material and non-interactive BatchMode. The scan is a
//! read-only inspection of the `/data/<cli>/bin` installation convention.

use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

use crate::models::Machine;
use crate::runner::version::parse_version;

pub const SCAN_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredAgent {
    pub key: String,
    pub binary_path: String,
    pub version_output: String,
    pub version: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MachineScanReport {
    pub agents: Vec<DiscoveredAgent>,
    pub raw_output: String,
}

const KNOWN_CLIS: [&str; 7] = [
    "claude",
    "codex",
    "opencode",
    "pi",
    "codebuddy",
    "grok",
    "freehand",
];

fn scan_script() -> String {
    let names = KNOWN_CLIS.join(" ");
    format!(
        r#"set -u
for name in {names}; do
  dir="/data/$name/bin"
  [ -d "$dir" ] || continue
  bin=""
  for candidate in "$dir"/*; do
    [ -f "$candidate" ] && [ -x "$candidate" ] || continue
    bin="$candidate"
    break
  done
  [ -n "$bin" ] || continue
  ver="$(timeout 8s "$bin" --version 2>/dev/null | head -n 1 | tr '\t' ' ')"
  sha="$(sha256sum "$bin" 2>/dev/null | awk '{{print $1}}')"
  printf 'AGENT\t%s\t%s\t%s\t%s\n' "$name" "$bin" "$ver" "$sha"
done
"#
    )
}

fn parse_scan_output(output: &str) -> MachineScanReport {
    let mut agents = Vec::new();
    for line in output.lines() {
        let mut parts = line.splitn(5, '\t');
        if parts.next() != Some("AGENT") {
            continue;
        }
        let Some(key) = parts.next() else { continue };
        let Some(binary_path) = parts.next() else {
            continue;
        };
        let Some(version_output) = parts.next() else {
            continue;
        };
        let sha256 = parts.next().unwrap_or("").trim().to_string();
        let key = normalize_agent_key(key);
        agents.push(DiscoveredAgent {
            key: key.to_string(),
            binary_path: binary_path.trim().to_string(),
            version: parse_version(version_output).unwrap_or_default(),
            version_output: version_output.trim().to_string(),
            sha256,
        });
    }
    MachineScanReport {
        agents,
        raw_output: output.to_string(),
    }
}

pub fn normalize_agent_key(key: &str) -> &str {
    match key {
        "claude" => "claude-code",
        other => other,
    }
}

/// Run the remote scan. SSH authentication must already be passwordless; the
/// command never prompts and fails closed when a key or host permission is absent.
pub async fn scan_machine(machine: &Machine) -> Result<MachineScanReport> {
    let mut command = crate::runner::ssh::ssh_command(machine, "bash -s");
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().context("spawn ssh scanner")?;
    child
        .stdin
        .as_mut()
        .context("ssh scanner stdin")?
        .write_all(scan_script().as_bytes())
        .await
        .context("write ssh scanner script")?;
    drop(child.stdin.take());
    let output = match tokio::time::timeout(SCAN_TIMEOUT, child.wait_with_output()).await {
        Ok(output) => output.context("wait for ssh scanner")?,
        Err(_) => anyhow::bail!(
            "machine scan timed out after {} seconds",
            SCAN_TIMEOUT.as_secs()
        ),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("ssh scan failed: {}", stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    Ok(parse_scan_output(&stdout))
}

/// Apply a successful scan to preset agents known to the validator. Agents are
/// deliberately not created from scratch: the seeded presets carry the correct
/// protocol command templates, while the machine supplies location/version and
/// execution placement.
pub fn apply_scan_to_agents(
    conn: &rusqlite::Connection,
    machine_id: i64,
    report: &MachineScanReport,
    now: i64,
) -> Result<usize> {
    let tx = conn.unchecked_transaction()?;
    let mut changed = false;
    // A rescan is authoritative for preset CLIs on this machine: if a binary
    // disappeared, the row must not continue executing stale remote evidence.
    for key in KNOWN_CLIS.iter().map(|key| normalize_agent_key(key)) {
        if report.agents.iter().any(|agent| agent.key == key) {
            continue;
        }
        changed |= tx.execute(
            "UPDATE agents SET enabled = 0, updated_at = ?3
             WHERE (key = ?1 OR preset_key = ?1 OR client_family = ?1)
               AND enabled=1 AND id IN (SELECT agent_id FROM agent_machines WHERE machine_id = ?2)",
            rusqlite::params![key, machine_id, now],
        )? > 0;
    }
    let mut applied = 0;
    for discovered in &report.agents {
        let agent_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM agents WHERE key = ?1 OR preset_key = ?1 OR client_family = ?1 ORDER BY id LIMIT 1",
                [&discovered.key],
                |row| row.get(0),
            )
            .optional()?;
        let Some(agent_id) = agent_id else { continue };
        let assigned = crate::store::machine_for_agent(&tx, agent_id)?;
        if assigned.as_ref().is_some_and(|m| m.id != machine_id) {
            continue;
        }
        let existing = crate::store::get_agent(&tx, agent_id)?.unwrap();
        changed |= assigned.is_none()
            || existing.binary_path != discovered.binary_path
            || existing.last_version != discovered.version
            || existing.last_binary_sha256 != discovered.sha256
            || (!existing.enabled
                && !tx.query_row(
                    "SELECT operator_disabled FROM agents WHERE id=?1",
                    [agent_id],
                    |r| r.get::<_, bool>(0),
                )?);

        tx.execute(
            "UPDATE agents SET binary_path = ?2, use_tap = 0, enabled = NOT operator_disabled,
               last_version = ?3, last_binary_sha256 = ?4, version_checked_at = ?5, updated_at = ?5
             WHERE id = ?1",
            rusqlite::params![
                agent_id,
                discovered.binary_path,
                discovered.version,
                discovered.sha256,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO agent_machines (agent_id, machine_id, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(agent_id) DO UPDATE SET machine_id = excluded.machine_id, updated_at = excluded.updated_at",
            rusqlite::params![agent_id, machine_id, now],
        )?;
        applied += 1;
    }
    if changed {
        crate::store::bump_all_revisions(&tx)?;
    }
    tx.commit()?;
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scan_rows() {
        let report = parse_scan_output(
            "AGENT\tclaude\t/data/claude/bin/claude\t2.1.347 (Claude Code)\tabc\nAGENT\tcodex\t/data/codex/bin/codex\tcodex-cli 0.177.4\tdef\nAGENT\tfreehand\t/data/freehand/bin/freehand\tfreehand 0.1.5\tghi\n",
        );
        assert_eq!(report.agents.len(), 3);
        assert_eq!(report.agents[0].key, "claude-code");
        assert_eq!(report.agents[0].version, "2.1.347");
        assert_eq!(report.agents[1].binary_path, "/data/codex/bin/codex");
        assert_eq!(report.agents[2].key, "freehand");
        assert_eq!(report.agents[2].version, "0.1.5");
    }

    #[test]
    fn apply_scan_enables_discovered_and_rescan_disables_missing_presets() {
        let db = crate::db::Db::open_memory().unwrap();
        db.with(|conn| {
            assert!(crate::seed::seed_if_empty(conn, 1)?);
            let machine_id = crate::store::upsert_machine(conn, "127.0.0.1", 22, 1)?;
            let report = MachineScanReport {
                agents: vec![
                    DiscoveredAgent {
                        key: "claude-code".to_string(),
                        binary_path: "/data/claude/bin/claude".to_string(),
                        version_output: String::new(),
                        version: "2.1.347".to_string(),
                        sha256: "a".repeat(64),
                    },
                    DiscoveredAgent {
                        key: "codex".to_string(),
                        binary_path: "/data/codex/bin/codex".to_string(),
                        version_output: String::new(),
                        version: "0.177.4".to_string(),
                        sha256: "b".repeat(64),
                    },
                    DiscoveredAgent {
                        key: "freehand".to_string(),
                        binary_path: "/data/freehand/bin/freehand".to_string(),
                        version_output: String::new(),
                        version: "0.1.5".to_string(),
                        sha256: "c".repeat(64),
                    },
                ],
                raw_output: String::new(),
            };
            assert_eq!(apply_scan_to_agents(conn, machine_id, &report, 2)?, 3);
            let enabled: i64 = conn.query_row(
                "SELECT COUNT(*) FROM agents WHERE key IN ('claude-code','codex','freehand') AND enabled = 1",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(enabled, 3);

            conn.execute("UPDATE agents SET enabled=0,operator_disabled=1 WHERE key='freehand'",[])?;
            apply_scan_to_agents(conn,machine_id,&report,3)?;
            assert!(!conn.query_row("SELECT enabled FROM agents WHERE key='freehand'",[],|r|r.get::<_,bool>(0))?);
            let second=crate::store::upsert_machine(conn,"192.0.2.100",22,4)?;
            assert_eq!(apply_scan_to_agents(conn,second,&report,5)?,0);
            let rescan = MachineScanReport {
                agents: report.agents[..1].to_vec(),
                raw_output: String::new(),
            };
            apply_scan_to_agents(conn, machine_id, &rescan, 3)?;
            let codex_enabled: bool = conn.query_row(
                "SELECT enabled FROM agents WHERE key = 'codex'",
                [],
                |row| row.get(0),
            )?;
            assert!(!codex_enabled);
            Ok(())
        })
        .unwrap();
    }
}
