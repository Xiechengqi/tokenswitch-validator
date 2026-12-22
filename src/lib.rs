use anyhow::Context;
mod api;
pub mod auth;
pub mod db;
pub mod embed;
pub mod machines;
pub mod matrix;
pub mod models;
pub mod ops;
mod provider_icons;
pub mod reconcile;
mod retention;
pub mod router_client;
pub mod router_import;
pub mod runner;
pub mod scheduler;
pub mod seed;
mod selfupgrade;
pub mod store;
pub mod util;
mod web;

use anyhow::Result;
use axum::{extract::State, routing::get, Json, Router};
use clap::Parser;
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};
use tracing::info;

fn default_data_dir() -> PathBuf {
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".tokenswitch-validator"))
        .unwrap_or_default()
}

#[derive(Parser, Clone, Debug)]
#[command(
    name = "tokenswitch-validator",
    version,
    about = "Provider x Agent client compatibility validator"
)]
pub struct Config {
    /// HTTP listen address
    #[arg(long, env = "TSV_LISTEN", default_value = "127.0.0.1:8790")]
    pub listen: String,
    /// Data directory (defaults to $HOME/.tokenswitch-validator)
    #[arg(long, env = "TSV_DATA_DIR", default_value_os_t = default_data_dir(), hide_default_value = true)]
    pub data_dir: PathBuf,
    /// Public base URL of this service, e.g. https://status.example.com.
    /// Optional: when empty, embed URLs and SVG footer links derive the
    /// service identity from each request's Host header instead.
    #[arg(long, env = "TSV_PUBLIC_BASE_URL", default_value = "")]
    pub public_base_url: String,
    /// Trusted proxy IPs or CIDRs, comma separated
    #[arg(long, env = "TSV_TRUSTED_PROXIES", default_value = "")]
    pub trusted_proxies: String,
    /// Header carrying the client IP when the peer is a trusted proxy
    #[arg(long, env = "TSV_CLIENT_IP_HEADER", default_value = "")]
    pub client_ip_header: String,
    /// Admin password. When empty (the default) the admin panel is fully
    /// open: no login, no sessions. When set it seeds the initial credential;
    /// once a password exists the database is authoritative and later changes
    /// happen in the admin UI (they survive restarts).
    #[arg(long, env = "TSV_ADMIN_PASSWORD", default_value = "")]
    pub admin_password: String,
    /// Set at startup when the database already holds an admin password
    /// hash. Authentication then stays on even if a later restart omits
    /// `--admin-password`: once enabled, auth never silently fails open.
    #[arg(skip)]
    pub password_in_db: bool,
}

impl Config {
    /// Authentication is opt-in: a startup password enables it, and once a
    /// password hash exists in the database it stays enabled.
    pub fn auth_enabled(&self) -> bool {
        self.password_in_db || !self.admin_password.trim().is_empty()
    }
}

impl Config {
    pub fn trusted_nets(&self) -> Vec<ipnet::IpNet> {
        self.trusted_proxies
            .split(',')
            .filter_map(|s| {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else if t.contains('/') {
                    t.parse().ok()
                } else if let Ok(ip) = t.parse::<std::net::IpAddr>() {
                    Some(ipnet::IpNet::from(ip))
                } else {
                    None
                }
            })
            .collect()
    }
}

pub struct AppState {
    pub(crate) ops_online: std::sync::atomic::AtomicBool,
    pub(crate) evidence_cache: Arc<std::sync::Mutex<Option<api::data::EvidenceCache>>>,
    pub db: Arc<db::Db>,
    pub config: Config,
    pub sessions: RwLock<HashMap<String, auth::SessionInfo>>,
    pub login_throttle: std::sync::Mutex<auth::LoginThrottle>,
    pub events: broadcast::Sender<String>,
    pub started_at: i64,
    /// Fires once when a termination signal arrives. Long-lived responses
    /// (SSE) select on it so graceful shutdown can actually drain, and the
    /// force-exit watchdog arms on it. Distinct from the orchestrator cascade
    /// token, which is cancelled only after connections drain.
    pub shutdown: runner::orchestrator::CancellationToken,
    pub orchestrator: Arc<runner::orchestrator::Orchestrator>,
    pub(crate) upgrade_jobs: crate::web::upgrade::UpgradeJobs,
    /// Polled self-upgrade jobs of the service binary itself.
    pub(crate) service_jobs: crate::web::service::ServiceJobs,
    /// Raised while any service action (restart/upgrade/rollback) is in
    /// flight; those actions end the process, so they must be exclusive.
    pub import_lock: tokio::sync::Mutex<()>,
    pub service_action: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Cached release metadata for the settings version card; refreshed at
    /// startup, periodically, and on demand.
    pub release_meta: RwLock<Option<selfupgrade::ReleaseMeta>>,
    /// Set if a requested exec fails and this process remains online.
    pub(crate) restart_error: RwLock<Option<String>>,
    /// Original executable path and arguments used for in-place restart.
    pub restart_spec: Option<selfupgrade::RestartSpec>,
    /// Shared HTTP client for outbound control-plane calls.
    pub http_client: reqwest::Client,
}

impl AppState {
    pub(crate) async fn begin_import(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, web::WebError> {
        let guard = self.import_lock.lock().await;
        if self
            .service_action
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(web::WebError::bad_request("服务维护中，请稍后再试"));
        }
        Ok(guard)
    }

    pub fn new(
        db: db::Db,
        config: Config,
        orchestrator: Arc<runner::orchestrator::Orchestrator>,
        events: broadcast::Sender<String>,
    ) -> Arc<Self> {
        let tx = events;
        Arc::new(AppState {
            ops_online: Default::default(),
            evidence_cache: Default::default(),
            db: Arc::new(db),
            config,
            sessions: RwLock::new(HashMap::new()),
            login_throttle: std::sync::Mutex::new(auth::LoginThrottle::new()),
            events: tx,
            started_at: util::now_millis(),
            orchestrator: orchestrator.clone(),
            upgrade_jobs: crate::web::upgrade::new_registry(),
            service_jobs: crate::web::service::new_registry(),
            import_lock: tokio::sync::Mutex::new(()),
            service_action: orchestrator.maintenance.clone(),
            release_meta: RwLock::new(None),
            restart_error: RwLock::new(None),
            restart_spec: selfupgrade::RestartSpec::capture().ok(),
            http_client: reqwest::Client::builder()
                .user_agent(concat!("tokenswitch-validator/", env!("CARGO_PKG_VERSION")))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            shutdown: runner::orchestrator::CancellationToken::new(),
        })
    }

    /// Run a blocking db closure on the blocking thread pool.
    pub async fn db<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.with(f))
            .await
            .context("db task join")?
    }
}

async fn healthz(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, axum::http::StatusCode> {
    let (active, last) = state
        .db(|c| {
            Ok(c.query_row(
                "SELECT count(*) FILTER(WHERE status='running'),max(finished_at) FROM runs WHERE purpose='matrix'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
            )?)
        })
        .await
        .map_err(|_| axum::http::StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "active_runs": active,
        "last_run_finished_at": last,
    })))
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .with_state(state.clone())
        .merge(web::router(state.clone()))
        .merge(api::router(state))
}

/// Open an installation and start its background tasks after the socket
/// has been reserved. The binary owns signal handling and shutdown policy.
pub struct Runtime {
    pub tap_handle: runner::tap::TapHandle,
    pub installation_lock: std::fs::File,
    pub app: Arc<AppState>,
    pub cancel: runner::orchestrator::CancellationToken,
    pub worker: tokio::task::JoinHandle<Result<()>>,
    pub stop_reconcile: tokio::sync::watch::Sender<bool>,
}

pub async fn start(mut config: Config, addr: SocketAddr) -> Result<Runtime> {
    anyhow::ensure!(
        !config.data_dir.as_os_str().is_empty(),
        "Cannot determine data directory. Set HOME, TSV_DATA_DIR or --data-dir."
    );
    std::fs::create_dir_all(&config.data_dir)?;
    let installation_lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(config.data_dir.join(".validator.lock"))?;
    installation_lock
        .try_lock()
        .context("cannot lock data directory, another Validator may be running")?;
    let db = db::Db::open(&config.data_dir.join("validator.db"))?;
    db.with(|c| seed::seed_if_empty(c, util::now_millis()))?;
    // Authentication is opt-in (§12 revised): without --admin-password the
    // admin panel is fully open and no credential material is created at all.
    // With it, the given password seeds the first credential only; afterwards
    // the database hash is authoritative so UI password changes persist.
    config.password_in_db = db.with(|c| {
        Ok(store::get_setting(c, auth::PASSWORD_HASH_KEY)?
            .is_some_and(|hash| !hash.trim().is_empty()))
    })?;
    if !config.admin_password.trim().is_empty() {
        let pw = config.admin_password.clone();
        db.with(move |c| auth::install_startup_password(c, &pw))?;
        config.password_in_db = true;
        info!("admin authentication enabled via --admin-password");
    } else if config.password_in_db {
        info!("admin authentication enabled: password hash present in database");
    } else {
        info!("admin authentication disabled; /admin is open (set --admin-password to enable)");
    }
    anyhow::ensure!(
        addr.ip().is_loopback() || config.auth_enabled(),
        "remote management requires --admin-password or TSV_ADMIN_PASSWORD"
    );
    db.with(|c|{
        let tx=c.unchecked_transaction()?;
        let now=util::now_millis();
        tx.execute("UPDATE scenario_results SET status='error',reason_code='interrupted',finished_at=?1 WHERE status IN ('running','queued')",[now])?;
        tx.execute("UPDATE ops_jobs SET state='interrupted',reason='restart',updated=?1,version=version+1 WHERE state IN ('queued','starting','running','cancelling')",[now])?;
        tx.execute("UPDATE cell_results SET status='cancelled',summary='服务重启中断',finished_at=?1 WHERE purpose='diagnostic' AND status IN ('running','queued')",[now])?;
        if tx.execute("UPDATE cell_results SET status='cancelled',summary='服务重启中断',finished_at=?1 WHERE status IN ('running','queued')",[now])?>0 {store::bump_all_revisions(&tx)?;}
        tx.execute("UPDATE runs SET status='cancelled',finished_at=?1 WHERE status IN ('running','queued')",[now])?;
        tx.commit()?; Ok(())
    })?;
    let (events_tx, _rx) = broadcast::channel::<String>(256);
    let orch_config = runner::orchestrator::OrchestratorConfig {
        max_concurrent: db
            .with(|c| Ok(store::load_settings(c)?.concurrency.clamp(1, 8) as usize))?,
        events: Some(events_tx.clone()),
        ..runner::orchestrator::OrchestratorConfig::default()
    };
    let tap_db = Arc::new(db::Db::open(&config.data_dir.join("validator.db"))?);
    let (tap, tap_handle) = runner::tap::Tap::start(tap_db).await?;
    tracing::info!(port = tap.port(), "tap listener started");
    let mut orch = runner::orchestrator::Orchestrator::new(
        Arc::new(db::Db::open(&config.data_dir.join("validator.db"))?),
        config.data_dir.clone(),
        orch_config,
    );
    orch.set_tap(tap);
    let orchestrator = Arc::new(orch);
    let state = AppState::new(db, config.clone(), orchestrator, events_tx);

    // A leftover upgrade journal means the previous process died mid-upgrade
    // (ideally: for the restart it scheduled itself). Judge the outcome now
    // that this process is the evidence, and record it for the version card.
    if let Some(outcome) = selfupgrade::resolve_upgrade_journal(&config.data_dir) {
        info!(status = %outcome.status, detail = %outcome.detail, "self-upgrade outcome resolved");
        let action = format!("service_upgrade_{}", outcome.status);
        let detail = outcome.detail.clone();
        let now = util::now_millis();
        let _ = state.db.with(move |conn| {
            conn.execute(
                "INSERT INTO audit_log (at, actor_ip, action, detail) VALUES (?1, '', ?2, ?3)",
                rusqlite::params![now, action, detail],
            )?;
            Ok(())
        });
    }

    // Warm the release-metadata cache so the first settings visit already
    // has an answer; refresh periodically afterwards. Fully detached: the
    // network must never gate startup.
    if std::env::var_os("TSV_OFFLINE").is_none() {
        let web_state = web::WebState { app: state.clone() };
        tokio::spawn(async move {
            loop {
                web::service::refresh_release_meta(&web_state).await;
                tokio::time::sleep(std::time::Duration::from_secs(30 * 60)).await;
            }
        });
    }

    let cancel = runner::orchestrator::CancellationToken::new();
    let worker_handle = state.orchestrator.spawn_worker(cancel.clone());

    let scheduler = Arc::new(
        scheduler::Scheduler::new(
            state.db.clone(),
            state.orchestrator.clone(),
            scheduler::SchedulerConfig {
                tick_interval: std::time::Duration::from_secs(60),
                auto_cooldown: std::time::Duration::from_secs(24 * 3600),
                clock: Arc::new(scheduler::SystemClock),
            },
        )
        .with_app(state.clone()),
    );
    scheduler.start(cancel.clone());

    let (reconcile_stop_tx, reconcile_stop_rx) = tokio::sync::watch::channel(false);
    reconcile::spawn_worker(state.db.clone(), reconcile_stop_rx);

    Ok(Runtime {
        tap_handle,
        installation_lock,
        app: state,
        cancel,
        worker: worker_handle,
        stop_reconcile: reconcile_stop_tx,
    })
}
