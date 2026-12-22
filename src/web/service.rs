//! Service version management endpoints: restart, self-upgrade with a
//! polled job, rollback, release checks and the version panel data backing
//! the settings page.
//!
//! Process replacement makes this unlike every other endpoint: the response
//! to a successful restart/upgrade/rollback is the last thing the old
//! process ever says. Everything after that — health confirmation, outcome
//! display — is reconstructed by the new process from the journal, and the
//! browser learns it by polling `service_version_info`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::selfupgrade as su;
use crate::util;
use crate::web::{audit, ClientIp, WebError, WebState};

/// Cap on the release download. The real binary is tens of megabytes;
/// anything beyond half a gigabyte is a mirror malfunction, not a release.
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceJob {
    pub phase: String,
    pub log: String,
    pub done: bool,
    pub restarting: bool,
    pub error: String,
    pub finished_at: i64,
}

impl ServiceJob {
    fn new() -> Self {
        Self {
            phase: "starting".to_string(),
            log: String::new(),
            done: false,
            restarting: false,
            error: String::new(),
            finished_at: 0,
        }
    }

    fn line(&mut self, text: impl AsRef<str>) {
        self.log.push_str(text.as_ref());
        self.log.push('\n');
    }
}

pub(crate) type ServiceJobs = Arc<Mutex<HashMap<String, ServiceJob>>>;

pub(crate) fn new_registry() -> ServiceJobs {
    Arc::new(Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------------------
// Version panel data for the settings page
// ---------------------------------------------------------------------------

pub(crate) struct VersionPanelData {
    pub version: String,
    pub commit: String,
    pub build_time: String,
    pub uptime_text: String,
    pub exe_path: String,
    pub rollback_available: bool,
    pub service_manager: String,
    pub service_active: bool,
    pub service_state_text: String,
    pub release_available: bool,
    pub release_error: String,
    pub release_size_text: String,
    pub release_checked_text: String,
    pub outcome_text: String,
    pub outcome_ok: bool,
}

pub(crate) fn format_uptime(secs: i64) -> String {
    if secs < 0 {
        return "--".to_string();
    }
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let minutes = (secs % 3600) / 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days} 天"));
    }
    if hours > 0 || days > 0 {
        parts.push(format!("{hours} 小时"));
    }
    parts.push(format!("{minutes} 分钟"));
    parts.join(" ")
}

fn format_bytes(bytes: u64) -> String {
    let mib = bytes as f64 / 1024.0 / 1024.0;
    if mib >= 1.0 {
        format!("{mib:.1} MiB")
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

/// Assemble everything the settings version card renders. Cheap and local
/// except the release meta, which is served from the cache that the
/// background check keeps warm.
pub(crate) async fn version_panel_data(state: &WebState) -> VersionPanelData {
    let exe = su::current_exe_path().unwrap_or_else(|_| PathBuf::from("unknown"));
    let rollback_available = su::backup_path_for(&exe).is_file();
    let status = tokio::task::spawn_blocking(su::detect_service_status)
        .await
        .unwrap_or(su::ServiceStatus {
            manager: su::ServiceManager::Nohup,
            active: true,
            active_state: None,
        });
    let uptime_secs = (util::now_millis() - state.app.started_at) / 1000;

    let cached = state.app.release_meta.read().await.clone();
    let (release_available, release_error, release_size_text, release_checked_text) = match &cached
    {
        Some(meta) => {
            let age_secs = (util::now_millis() - meta.checked_at) / 1000;
            (
                meta.available,
                meta.error.clone().unwrap_or_default(),
                meta.content_length.map(format_bytes).unwrap_or_default(),
                if meta.checked_at == 0 {
                    String::new()
                } else {
                    format!("{} 秒前检查", age_secs.max(0))
                },
            )
        }
        None => (false, String::new(), String::new(), "尚未检查".to_string()),
    };

    let outcome: Option<su::UpgradeOutcome> =
        su::read_json_file(&su::outcome_path(&state.app.config.data_dir));
    let (outcome_text, outcome_ok) = match &outcome {
        Some(o) => {
            let when = crate::util::format_time(o.finished_at, 480);
            (format!("{} · {}", when, o.detail), o.status == "success")
        }
        None => (String::new(), true),
    };

    VersionPanelData {
        version: su::build_version().to_string(),
        commit: su::build_commit().to_string(),
        build_time: su::build_time().to_string(),
        uptime_text: format_uptime(uptime_secs),
        exe_path: exe.to_string_lossy().to_string(),
        rollback_available,
        service_manager: match status.manager {
            su::ServiceManager::Systemd => "systemd",
            su::ServiceManager::Nohup => "nohup",
        }
        .to_string(),
        service_active: status.active,
        service_state_text: status.active_state.clone().unwrap_or_default(),
        release_available,
        release_error,
        release_size_text,
        release_checked_text,
        outcome_text,
        outcome_ok,
    }
}

/// Refresh the cached release metadata. Called by the startup warmer and
/// the manual check button; concurrent refreshes are harmless because the
/// write is a single atomic replace.
pub(crate) async fn refresh_release_meta(state: &WebState) {
    let client = state.app.http_client.clone();
    let meta = su::fetch_release_meta(&client).await;
    *state.app.release_meta.write().await = Some(meta);
}

pub(crate) async fn service_check_updates(
    State(state): State<WebState>,
    ip: ClientIp,
) -> Result<axum::response::Redirect, WebError> {
    refresh_release_meta(&state).await;
    audit(
        &state,
        ip,
        "service_release_checked",
        "release metadata refreshed",
    )
    .await;
    Ok(axum::response::Redirect::to("/admin/settings"))
}

// ---------------------------------------------------------------------------
// Small JSON endpoint the browser polls across a restart
// ---------------------------------------------------------------------------

pub(crate) async fn service_version_info(State(state): State<WebState>) -> Json<Value> {
    Json(json!({
        "version": su::build_version(),
        "commit": su::build_commit(),
        "startedAt": state.app.started_at,
        "uptimeSecs": (util::now_millis() - state.app.started_at) / 1000,
    }))
}

// ---------------------------------------------------------------------------
// Restart and rollback
// ---------------------------------------------------------------------------

/// Service controls always speak JSON, including on admission failures.
pub(crate) struct ActionError(WebError);

impl From<WebError> for ActionError {
    fn from(err: WebError) -> Self {
        Self(err)
    }
}

impl IntoResponse for ActionError {
    fn into_response(self) -> Response {
        let (status, _, detail) = self.0.details();
        (status, Json(json!({"error":detail}))).into_response()
    }
}

/// Serialize service actions: restart, rollback and at most one upgrade may
/// be in flight at a time, because every one of them ends this process.
pub(super) struct Maintenance(Option<Arc<AtomicBool>>);
impl Maintenance {
    fn until_exit(mut self) {
        self.0.take();
    }
}
impl Drop for Maintenance {
    fn drop(&mut self) {
        if let Some(flag) = self.0.take() {
            flag.store(false, Ordering::SeqCst);
        }
    }
}
pub(super) fn try_acquire(state: &WebState) -> Result<Maintenance, WebError> {
    if state
        .app
        .service_action
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(WebError::bad_request("已有服务操作在进行中，请稍后"));
    }
    let guard = Maintenance(Some(state.app.service_action.clone()));
    if state.app.orchestrator.busy() {
        return Err(WebError::bad_request(
            "有测试正在运行或排队。请在兼容矩阵中停用自动调度，等待任务结束后重试。",
        ));
    }
    if state.app.import_lock.try_lock().is_err() {
        return Err(WebError::bad_request(
            "正在同步资源或更新配置，请等待操作完成后重试。",
        ));
    }
    Ok(guard)
}

fn restart_spec_and_log(state: &WebState) -> Result<(su::RestartSpec, PathBuf), WebError> {
    let spec = state
        .app
        .restart_spec
        .clone()
        .ok_or_else(|| WebError::bad_request("进程启动参数不可用，无法安全重启"))?;
    let log = su::service_log_path(&state.app.config.data_dir);
    Ok((spec, log))
}

fn schedule(state: &WebState) -> Result<String, WebError> {
    let (spec, log) = restart_spec_and_log(state)?;
    let status = su::detect_service_status();
    let strategy = su::RestartStrategy::from_manager(status.manager);
    let script = su::render_restart_script(strategy, &spec, &log);
    su::schedule_restart(&script).map_err(|e| WebError::internal(anyhow::anyhow!("{e:#}")))?;
    Ok(strategy.label().to_string())
}

pub(crate) async fn service_restart(
    State(state): State<WebState>,
    ip: ClientIp,
) -> Result<Json<Value>, ActionError> {
    let guard = try_acquire(&state)?;
    let strategy = schedule(&state)?;
    guard.until_exit();
    audit(
        &state,
        ip,
        "service_restart_scheduled",
        &format!("restart via {strategy}"),
    )
    .await;
    // The guard deliberately stays raised: the process is about to die and
    // a second action in the remaining second would only muddy the water.
    Ok(Json(json!({ "ok": true, "strategy": strategy })))
}

pub(crate) async fn service_rollback(
    State(state): State<WebState>,
    ip: ClientIp,
) -> Result<Json<Value>, ActionError> {
    let guard = try_acquire(&state)?;
    let strategy = rollback_inner(&state).await?;
    guard.until_exit();
    audit(
        &state,
        ip,
        "service_rollback_scheduled",
        &format!("rollback via {strategy}"),
    )
    .await;
    Ok(Json(json!({ "ok": true, "strategy": strategy })))
}

async fn rollback_inner(state: &WebState) -> Result<String, WebError> {
    let exe = su::current_exe_path().map_err(|e| WebError::internal(anyhow::anyhow!("{e:#}")))?;
    let backup = su::backup_path_for(&exe);
    if !backup.is_file() {
        return Err(WebError::bad_request("没有可回滚的备份二进制"));
    }
    // Copy rather than rename: the backup stays in place, so a mistaken
    // rollback can itself be rolled back, and the bytes are verified before
    // the process commits to them.
    let bytes = tokio::fs::read(&backup)
        .await
        .map_err(|e| WebError::internal(anyhow::anyhow!("读取备份失败：{e}")))?;
    let stage = su::next_path_for(&exe);
    tokio::fs::write(&stage, &bytes)
        .await
        .map_err(|e| WebError::internal(anyhow::anyhow!("写入回滚暂存失败：{e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o755)).await;
    }
    if let Err(err) = su::sanity_check_binary(&stage).await {
        let _ = tokio::fs::remove_file(&stage).await;
        return Err(WebError::bad_request(format!(
            "回滚备份自检失败，已放弃：{err:#}"
        )));
    }
    tokio::fs::rename(&stage, &exe)
        .await
        .map_err(|e| WebError::internal(anyhow::anyhow!("替换二进制失败：{e}")))?;
    schedule(state)
}

// ---------------------------------------------------------------------------
// Upgrade
// ---------------------------------------------------------------------------

pub(crate) async fn service_upgrade(
    State(state): State<WebState>,
    ip: ClientIp,
) -> Result<Json<Value>, ActionError> {
    let guard = try_acquire(&state)?;
    let Some(spec) = state.app.restart_spec.clone() else {
        return Err(WebError::bad_request("进程启动参数不可用，无法安全升级").into());
    };
    let job_id = format!("svcup-{}", util::now_millis());
    state
        .app
        .service_jobs
        .lock()
        .await
        .insert(job_id.clone(), ServiceJob::new());
    audit(
        &state,
        ip,
        "service_upgrade_started",
        "binary self-upgrade started",
    )
    .await;

    let jobs = state.app.service_jobs.clone();
    let data_dir = state.app.config.data_dir.clone();
    let client = state.app.http_client.clone();

    let job_key = job_id.clone();
    let state_clone = state.clone();
    tokio::spawn(async move {
        run_upgrade_job(jobs, job_key, spec, data_dir, client, guard, state_clone).await;
    });
    Ok(Json(json!({ "job": job_id })))
}

pub(crate) async fn service_upgrade_poll(
    State(state): State<WebState>,
    Path(job_id): Path<String>,
) -> Result<Json<Value>, ActionError> {
    let jobs = state.app.service_jobs.lock().await;
    let Some(job) = jobs.get(&job_id) else {
        return Err(WebError::not_found("升级任务不存在或已清理").into());
    };
    Ok(Json(json!({
        "phase": job.phase,
        "log": job.log,
        "done": job.done,
        "restarting": job.restarting,
        "error": job.error,
    })))
}

async fn job_line(jobs: &ServiceJobs, job_id: &str, text: impl AsRef<str>) {
    if let Some(job) = jobs.lock().await.get_mut(job_id) {
        job.line(text);
    }
}

async fn job_phase(jobs: &ServiceJobs, job_id: &str, phase: &str) {
    if let Some(job) = jobs.lock().await.get_mut(job_id) {
        job.phase = phase.to_string();
    }
}

async fn job_fail(jobs: &ServiceJobs, job_id: &str, err: anyhow::Error) {
    if let Some(job) = jobs.lock().await.get_mut(job_id) {
        job.line(format!("错误：{err:#}"));
        job.error = format!("{err:#}");
        job.phase = "failed".to_string();
        job.done = true;
        job.finished_at = util::now_millis();
    }
}

async fn run_upgrade_job(
    jobs: ServiceJobs,
    job_id: String,
    spec: su::RestartSpec,
    data_dir: PathBuf,
    client: reqwest::Client,
    guard: Maintenance,
    state: WebState,
) {
    let result = upgrade_steps(&jobs, &job_id, &spec, &data_dir, &client, &state).await;
    if let Err(err) = result {
        job_fail(&jobs, &job_id, err).await;
    } else {
        guard.until_exit();
    }
    // Success leaves the guard raised on purpose: the restart is seconds
    // away and no other service action may squeeze in.
}

async fn upgrade_steps(
    jobs: &ServiceJobs,
    job_id: &str,
    spec: &su::RestartSpec,
    data_dir: &std::path::Path,
    client: &reqwest::Client,
    state: &WebState,
) -> Result<()> {
    let exe = spec.exe.clone();
    let next = su::next_path_for(&exe);
    let url = su::release_binary_url();

    job_phase(jobs, job_id, "downloading").await;
    job_line(jobs, job_id, format!("下载发布包：{url}")).await;

    let response = client
        .get(&url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .context("下载请求失败")?;
    if !response.status().is_success() {
        bail!("发布包下载返回 HTTP {}", response.status());
    }
    if let Some(len) = response.content_length() {
        if len > MAX_DOWNLOAD_BYTES {
            bail!("发布包大小 {} 超出上限", len);
        }
    }
    let bytes = response.bytes().await.context("读取发布包内容失败")?;
    if bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
        bail!("发布包大小超出上限");
    }
    job_line(jobs, job_id, format!("下载完成，{} 字节", bytes.len())).await;

    job_phase(jobs, job_id, "verifying").await;
    let sha_url = format!("{url}.sha256");
    job_line(jobs, job_id, format!("获取校验文件：{sha_url}")).await;
    let sha_text = client
        .get(&sha_url)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .context("校验文件请求失败")?
        .error_for_status()
        .context("校验文件不存在（发布不完整）")?
        .text()
        .await
        .context("读取校验文件失败")?;
    let expected = su::parse_sha256_sidecar(&sha_text)?;
    let actual = su::sha256_hex(&bytes);
    if actual != expected {
        bail!(
            "sha256 校验不符：期望 {}…，实际 {}…",
            &expected[..16],
            &actual[..16]
        );
    }
    job_line(
        jobs,
        job_id,
        format!("sha256 校验通过（{}…）", &actual[..16]),
    )
    .await;

    tokio::fs::write(&next, &bytes)
        .await
        .context("写入暂存二进制失败")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o755))
            .await
            .context("设置可执行权限失败")?;
    }

    job_line(jobs, job_id, "新版本自检（版本、隔离库和 HTTP）…").await;
    if let Err(err) = su::sanity_check_binary(&next).await {
        let _ = tokio::fs::remove_file(&next).await;
        return Err(err).context("新版本自检失败");
    }
    job_line(jobs, job_id, "自检通过").await;

    let backup_path = data_dir.join(format!(
        "validator.db.pre-upgrade.{}.bak",
        uuid::Uuid::new_v4()
    ));
    state
        .app
        .db(move |c| {
            c.execute("VACUUM INTO ?1", [backup_path.to_string_lossy().as_ref()])?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&backup_path, std::fs::Permissions::from_mode(0o600))?;
            }
            let backup = rusqlite::Connection::open_with_flags(
                &backup_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            anyhow::ensure!(
                backup.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))? == "ok",
                "备份校验失败"
            );
            Ok(())
        })
        .await?;
    job_line(jobs, job_id, "数据库备份已校验").await;
    job_phase(jobs, job_id, "installing").await;
    let backup = su::backup_path_for(&exe);
    let current = tokio::fs::read(&exe).await.context("读取当前二进制失败")?;
    tokio::fs::write(&backup, &current)
        .await
        .context("写入备份失败")?;
    job_line(
        jobs,
        job_id,
        format!("当前版本已备份到 {}", backup.display()),
    )
    .await;

    let journal = su::UpgradeJournal {
        target_sha256: actual.clone(),
        backup_path: backup.to_string_lossy().to_string(),
        exe_path: exe.to_string_lossy().to_string(),
        from_version: su::build_version().to_string(),
        started_at: util::now_millis(),
    };
    su::write_json_file(&su::journal_path(data_dir), &journal).context("写入升级日志失败")?;

    tokio::fs::rename(&next, &exe)
        .await
        .context("替换二进制失败")?;
    job_line(jobs, job_id, "新版本已安装").await;

    job_phase(jobs, job_id, "restarting").await;
    let status = su::detect_service_status();
    let strategy = su::RestartStrategy::from_manager(status.manager);
    let log = su::service_log_path(data_dir);
    let script = su::render_restart_script(strategy, spec, &log);
    su::schedule_restart(&script).context("重启调度失败")?;
    job_line(
        jobs,
        job_id,
        format!(
            "重启已调度（{label}），服务将在数秒内切换",
            label = strategy.label()
        ),
    )
    .await;
    if let Some(job) = jobs.lock().await.get_mut(job_id) {
        job.done = true;
        job.restarting = true;
        job.finished_at = util::now_millis();
    }
    audit(
        state,
        ClientIp(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)),
        "service_upgrade_installed",
        &format!(
            "upgrade to sha256 {}… installed, restart scheduled",
            &actual[..12]
        ),
    )
    .await;
    Ok(())
}
