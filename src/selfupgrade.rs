//! Self version management: build provenance, service-manager detection,
//! release checks, restart/upgrade/rollback machinery.
//!
//! The shape follows the Router's version management, scaled to this
//! service's reality:
//!
//! - The binary self-upgrades in place: download to `<exe>.next`, verify
//!   against the release's `.sha256` sidecar, back the running binary up to
//!   `<exe>.bak`, atomically rename the newcomer over the install path,
//!   then restart. The running process is unaffected by the replace because
//!   Linux keeps the original inode alive until exit.
//! - Restart either delegates to systemd (when the unit exists and is
//!   active) or re-executes the binary through a detached shell script that
//!   preserves the exact command line and working directory — the service
//!   takes all its configuration from CLI flags, so losing argv would mean
//!   losing the deployment.
//! - Because the process dies mid-upgrade, progress survives in a journal
//!   file inside the data directory. The next boot resolves the journal
//!   into an outcome file the settings page can display.
//!
//! Threat model note: the `.sha256` sidecar is a checksum, not a signature —
//! it protects against truncated or corrupted downloads and mirror desync,
//! not against a compromised release account. That matches how the release
//! artifacts are produced today (`build.sh` emits the sidecar).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const SERVICE_UNIT: &str = "tokenswitch-validator.service";

/// GitHub `latest` release asset, per architecture. Override with
/// `TSV_RELEASE_BINARY_URL` — primarily so tests can point at a local
/// server, but also useful for mirrors.
pub fn release_binary_url() -> String {
    if let Ok(value) = std::env::var("TSV_RELEASE_BINARY_URL") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    #[cfg(target_arch = "x86_64")]
    let arch = "amd64";
    #[cfg(target_arch = "aarch64")]
    let arch = "arm64";
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let arch = "amd64";
    format!(
        "https://github.com/Xiechengqi/tokenswitch-validator/releases/download/latest/tokenswitch-validator-linux-{arch}"
    )
}

pub fn build_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn build_commit() -> &'static str {
    option_env!("TSV_GIT_COMMIT").unwrap_or("unknown")
}

pub fn build_time() -> &'static str {
    option_env!("TSV_BUILD_TIME").unwrap_or("unknown")
}

// ---------------------------------------------------------------------------
// Paths and process identity
// ---------------------------------------------------------------------------

/// Absolute path of the running binary. Linux reports ` (deleted)` when the
/// file was replaced after exec — exactly what a self-upgrade does — so the
/// suffix is stripped; the path is where the replacement lands by design.
pub fn current_exe_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("current_exe")?;
    let text = exe
        .to_string_lossy()
        .trim_end_matches(" (deleted)")
        .to_string();
    Ok(PathBuf::from(text))
}

pub fn backup_path_for(exe: &Path) -> PathBuf {
    with_suffix(exe, ".bak")
}

pub fn next_path_for(exe: &Path) -> PathBuf {
    with_suffix(exe, ".next")
}

fn with_suffix(exe: &Path, suffix: &str) -> PathBuf {
    let mut text = exe.as_os_str().to_owned();
    text.push(suffix);
    PathBuf::from(text)
}

/// Everything a nohup restart needs to re-create the exact process: binary,
/// original arguments and the working directory relative paths resolve
/// against. Captured once at startup — argv is immutable afterwards.
#[derive(Debug, Clone)]
pub struct RestartSpec {
    pub exe: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

impl RestartSpec {
    pub fn capture() -> Result<Self> {
        Ok(Self {
            exe: current_exe_path()?,
            args: std::env::args().skip(1).collect(),
            cwd: std::env::current_dir().context("current_dir")?,
        })
    }
}

/// Minimal shell quoting: wrap in single quotes, escape embedded quotes.
/// Sufficient for every path/argument this service can legitimately carry.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// ---------------------------------------------------------------------------
// Service manager detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManager {
    Systemd,
    Nohup,
}

#[derive(Debug, Clone)]
pub struct ServiceStatus {
    pub manager: ServiceManager,
    pub active: bool,
    pub active_state: Option<String>,
}

/// Inspect systemd for the unit. Anything short of "unit exists" — systemd
/// missing, the unit absent, systemctl erroring — falls back to nohup mode,
/// because that is how the binary runs when someone starts it by hand.
pub fn detect_service_status() -> ServiceStatus {
    let output = std::process::Command::new("systemctl")
        .args([
            "--no-pager",
            "show",
            "--property=ActiveState",
            "--property=LoadState",
            SERVICE_UNIT,
        ])
        .output();
    let fallback = || ServiceStatus {
        manager: ServiceManager::Nohup,
        active: true,
        active_state: Some("running".to_string()),
    };
    let Ok(output) = output else {
        return fallback();
    };
    if !output.status.success() {
        return fallback();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut active_state = None;
    let mut load_state = None;
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("ActiveState=") {
            active_state = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("LoadState=") {
            load_state = Some(v.to_string());
        }
    }
    let known = load_state
        .as_deref()
        .map(|s| s != "not-found" && s != "masked" && !s.is_empty())
        .unwrap_or(false);
    if !known {
        return fallback();
    }
    ServiceStatus {
        manager: ServiceManager::Systemd,
        active: active_state.as_deref() == Some("active"),
        active_state,
    }
}

// ---------------------------------------------------------------------------
// Restart
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartStrategy {
    Systemd,
    Nohup,
}

impl RestartStrategy {
    pub fn from_manager(manager: ServiceManager) -> Self {
        match manager {
            ServiceManager::Systemd => RestartStrategy::Systemd,
            ServiceManager::Nohup => RestartStrategy::Nohup,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RestartStrategy::Systemd => "systemd",
            RestartStrategy::Nohup => "nohup",
        }
    }
}

/// Build the detached restart script. The systemd path is a one-liner; the
/// nohup path terminates this process politely, escalates after a minute,
/// and re-executes the binary with its original arguments in its original
/// working directory, appending stdout to the data-dir service log so a
/// failed start leaves evidence.
pub fn render_restart_script(
    strategy: RestartStrategy,
    spec: &RestartSpec,
    log_path: &Path,
) -> String {
    match strategy {
        RestartStrategy::Systemd => format!("sleep 1; /bin/systemctl restart {SERVICE_UNIT}"),
        RestartStrategy::Nohup => {
            let pid = std::process::id();
            let args = spec
                .args
                .iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "sleep 1; \
                 kill -TERM {pid} 2>/dev/null; \
                 for i in $(seq 1 240); do \
                     if ! kill -0 {pid} 2>/dev/null; then break; fi; \
                     sleep 0.25; \
                 done; \
                 if kill -0 {pid} 2>/dev/null; then kill -KILL {pid} 2>/dev/null || true; fi; \
                 cd {cwd} && nohup {exe}{sep}{args} >> {log} 2>&1 &",
                pid = pid,
                cwd = shell_quote(&spec.cwd.to_string_lossy()),
                exe = shell_quote(&spec.exe.to_string_lossy()),
                sep = if args.is_empty() { "" } else { " " },
                args = args,
                log = shell_quote(&log_path.to_string_lossy()),
            )
        }
    }
}

/// Spawn the restart script detached from this process's lifetime: setsid
/// leaves the controlling terminal, stdio is null, and the one-second delay
/// inside the script lets the HTTP response that triggered the restart
/// reach its client first.
pub fn schedule_restart(script: &str) -> Result<()> {
    let result = std::process::Command::new("setsid")
        .args(["-f", "bash", "-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match result {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::process::Command::new("bash")
                .args(["-c", &format!("({script}) </dev/null >/dev/null 2>&1 &")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map(|_| ())
                .context("spawn restart child failed")
        }
        Err(err) => Err(err).context("spawn setsid restart child failed"),
    }
}

// ---------------------------------------------------------------------------
// Release metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseMeta {
    pub binary_url: String,
    pub available: bool,
    pub etag: Option<String>,
    pub content_length: Option<u64>,
    pub error: Option<String>,
    pub checked_at: i64,
}

pub async fn fetch_release_meta(client: &reqwest::Client) -> ReleaseMeta {
    let url = release_binary_url();
    let mut meta = ReleaseMeta {
        binary_url: url.clone(),
        checked_at: crate::util::now_millis(),
        ..ReleaseMeta::default()
    };
    match client
        .head(&url)
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        Ok(resp) => {
            if resp.status().is_success() || resp.status().is_redirection() {
                meta.available = true;
                if let Some(value) = resp.headers().get("etag") {
                    meta.etag = value.to_str().ok().map(str::to_string);
                }
                if let Some(value) = resp.headers().get("content-length") {
                    meta.content_length = value.to_str().ok().and_then(|v| v.trim().parse().ok());
                }
            } else {
                meta.error = Some(format!("HTTP {}", resp.status()));
            }
        }
        Err(err) => {
            meta.error = Some(err.to_string());
        }
    }
    meta
}

// ---------------------------------------------------------------------------
// Upgrade journal and outcome
// ---------------------------------------------------------------------------

/// Written just before the post-install restart. If the next boot finds it,
/// the upgrade was in flight when the old process died and the new one is
/// responsible for judging the result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeJournal {
    pub target_sha256: String,
    pub backup_path: String,
    pub exe_path: String,
    pub from_version: String,
    pub started_at: i64,
}

/// Resolution of a journal, written by the boot that follows the upgrade
/// restart. The settings page shows the newest outcome until the next
/// upgrade replaces it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeOutcome {
    pub status: String,
    pub detail: String,
    pub target_sha256: String,
    pub finished_at: i64,
}

pub fn journal_path(data_dir: &Path) -> PathBuf {
    data_dir.join("self-upgrade.json")
}

pub fn outcome_path(data_dir: &Path) -> PathBuf {
    data_dir.join("self-upgrade-outcome.json")
}

pub fn service_log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("service.log")
}

pub fn read_json_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_json_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Boot-time journal resolution. Compares the running binary against the
/// upgrade target: a match means the restart landed the new binary; anything
/// else means the restart failed and the old (or an unexpected) binary is
/// serving. Either way the journal is consumed exactly once.
pub fn resolve_upgrade_journal(data_dir: &Path) -> Option<UpgradeOutcome> {
    let journal_path = journal_path(data_dir);
    let journal: UpgradeJournal = read_json_file(&journal_path)?;
    let exe = PathBuf::from(&journal.exe_path);
    let outcome = match std::fs::read(&exe) {
        Ok(bytes) => {
            let actual = sha256_hex(&bytes);
            if actual == journal.target_sha256 {
                UpgradeOutcome {
                    status: "success".to_string(),
                    detail: format!(
                        "已升级到目标版本（sha256 {}…）",
                        &actual[..12.min(actual.len())]
                    ),
                    target_sha256: journal.target_sha256.clone(),
                    finished_at: crate::util::now_millis(),
                }
            } else {
                UpgradeOutcome {
                    status: "failed".to_string(),
                    detail: "重启后运行的并非目标版本，升级未生效；可尝试回滚或重新升级"
                        .to_string(),
                    target_sha256: journal.target_sha256.clone(),
                    finished_at: crate::util::now_millis(),
                }
            }
        }
        Err(err) => UpgradeOutcome {
            status: "failed".to_string(),
            detail: format!("无法读取二进制 {} 进行核对：{err}", journal.exe_path),
            target_sha256: journal.target_sha256.clone(),
            finished_at: crate::util::now_millis(),
        },
    };
    if let Err(err) = write_json_file(&outcome_path(data_dir), &outcome) {
        tracing::warn!(error = %err, "failed to persist upgrade outcome");
    }
    if let Err(err) = std::fs::remove_file(&journal_path) {
        tracing::warn!(error = %err, "failed to remove upgrade journal");
    }
    Some(outcome)
}

// ---------------------------------------------------------------------------
// Hashing and verification
// ---------------------------------------------------------------------------

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse the `.sha256` sidecar produced by build.sh: `<hex>  <filename>` or
/// just `<hex>`. Only the digest matters; the filename is informational.
pub fn parse_sha256_sidecar(text: &str) -> Result<String> {
    let first = text.lines().next().unwrap_or("").trim();
    let digest = first.split_whitespace().next().unwrap_or("");
    if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(digest.to_ascii_lowercase())
    } else {
        bail!("sha256 校验文件格式无法识别")
    }
}

/// The installation preflight: the candidate binary must answer `--version`
/// quickly. Downloaded artifacts can be corrupt in ways a checksum misses
/// when the sidecar itself was corrupted in the same incident.
pub async fn sanity_check_binary(path: &Path) -> Result<()> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(path)
            .kill_on_drop(true)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .context("版本自检超时")?
    .context("版本自检无法执行")?;
    anyhow::ensure!(
        output.status.success(),
        "版本自检退出码异常：{}",
        output.status
    );
    // Exercise migrations, templates and HTTP startup without any production data.
    let temp = tempfile::tempdir()?;
    let address = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let mut child = tokio::process::Command::new(path)
        .kill_on_drop(true)
        .env("TSV_OFFLINE", "1")
        .env_remove("TSV_ADMIN_PASSWORD")
        .arg("--listen")
        .arg(address.to_string())
        .arg("--data-dir")
        .arg(temp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()?;
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            anyhow::ensure!(child.try_wait()?.is_none(), "候选版本提前退出");
            if let Ok(resp) = client.get(format!("http://{address}/healthz")).send().await {
                if resp.status().is_success() {
                    client
                        .get(format!("http://{address}/admin"))
                        .send()
                        .await?
                        .error_for_status()?;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        child.kill().await?;
        anyhow::Ok(())
    })
    .await
    .context("候选版本启动超时")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_parses_standard_format() {
        let digest = "a".repeat(64);
        assert_eq!(
            parse_sha256_sidecar(&format!("{digest}  tokenswitch-validator-linux-amd64\n"))
                .unwrap(),
            digest
        );
        assert_eq!(
            parse_sha256_sidecar(&format!("{digest}\n")).unwrap(),
            digest
        );
        assert!(parse_sha256_sidecar("not a digest").is_err());
        assert!(parse_sha256_sidecar("").is_err());
    }

    #[test]
    fn shell_quote_roundtrips_spaces_and_quotes() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("with space"), "'with space'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn nohup_script_preserves_argv_and_cwd() {
        let spec = RestartSpec {
            exe: PathBuf::from("/usr/local/bin/tokenswitch-validator"),
            args: vec![
                "--listen".to_string(),
                "0.0.0.0:8790".to_string(),
                "--data-dir".to_string(),
                "./data dir".to_string(),
            ],
            cwd: PathBuf::from("/opt/validator"),
        };
        let script = render_restart_script(
            RestartStrategy::Nohup,
            &spec,
            Path::new("/opt/validator/data/service.log"),
        );
        assert!(
            script.contains("kill -TERM"),
            "terminates the current process: {script}"
        );
        assert!(
            script.contains("cd '/opt/validator'"),
            "returns to the original cwd: {script}"
        );
        assert!(
            script.contains("nohup '/usr/local/bin/tokenswitch-validator' '--listen' '0.0.0.0:8790' '--data-dir' './data dir'"),
            "re-executes with the exact argv: {script}"
        );
        assert!(
            script.contains(">> '/opt/validator/data/service.log'"),
            "appends to the service log: {script}"
        );
        assert!(
            script.contains("kill -KILL"),
            "escalates when termination stalls: {script}"
        );
    }

    #[test]
    fn systemd_script_restarts_the_unit() {
        let spec = RestartSpec {
            exe: PathBuf::from("/usr/local/bin/tokenswitch-validator"),
            args: vec![],
            cwd: PathBuf::from("/"),
        };
        let script = render_restart_script(RestartStrategy::Systemd, &spec, Path::new("/tmp/x"));
        assert!(script.contains("systemctl restart tokenswitch-validator.service"));
    }

    #[test]
    fn backup_and_next_paths_live_alongside_the_binary() {
        let exe = PathBuf::from("/usr/local/bin/tokenswitch-validator");
        assert_eq!(
            backup_path_for(&exe),
            PathBuf::from("/usr/local/bin/tokenswitch-validator.bak")
        );
        assert_eq!(
            next_path_for(&exe),
            PathBuf::from("/usr/local/bin/tokenswitch-validator.next")
        );
    }
}
