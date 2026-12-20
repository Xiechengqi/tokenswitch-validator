mod api;
mod auth;
mod machines;
mod matrix;
mod db;
mod embed;
mod models;
mod provider_icons;
mod reconcile;
mod router_client;
mod router_import;
mod runner;
mod scheduler;
mod seed;
mod store;
mod util;
mod web;

use anyhow::{Context, Result};
use axum::{extract::State, routing::get, Json, Router};
use clap::Parser;
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};
use tracing::info;

#[derive(Parser, Clone, Debug)]
#[command(
    name = "tokenswitch-validator",
    about = "Provider x Agent client compatibility validator"
)]
pub struct Config {
    /// HTTP listen address
    #[arg(long, env = "TSV_LISTEN", default_value = "0.0.0.0:8790")]
    pub listen: String,
    /// Data directory
    #[arg(long, env = "TSV_DATA_DIR", default_value = "./data")]
    pub data_dir: PathBuf,
    /// Public base URL of this service, e.g. https://validator.tokenswitch.org.
    /// Optional: when empty, embed URLs and the CSRF origin check derive the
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
    /// open: no login, no sessions, no TOTP. When set, exactly this password
    /// is required to sign in and it is re-installed as the authoritative
    /// password on every boot.
    #[arg(long, env = "TSV_ADMIN_PASSWORD", default_value = "")]
    pub admin_password: String,
}

impl Config {
    /// Authentication is opt-in: only an explicit startup password enables it.
    pub fn auth_enabled(&self) -> bool {
        !self.admin_password.trim().is_empty()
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
    pub db: Arc<db::Db>,
    pub config: Config,
    pub sessions: RwLock<HashMap<String, auth::SessionInfo>>,
    pub login_throttle: std::sync::Mutex<auth::LoginThrottle>,
    pub events: broadcast::Sender<String>,
    pub started_at: i64,
    pub last_run_finished_at: RwLock<Option<i64>>,
    pub active_runs: RwLock<i64>,
    pub orchestrator: Arc<runner::orchestrator::Orchestrator>,
}

impl AppState {
    pub fn new(
        db: db::Db,
        config: Config,
        orchestrator: Arc<runner::orchestrator::Orchestrator>,
        events: broadcast::Sender<String>,
    ) -> Arc<Self> {
        let tx = events;
        Arc::new(AppState {
            db: Arc::new(db),
            config,
            sessions: RwLock::new(HashMap::new()),
            login_throttle: std::sync::Mutex::new(auth::LoginThrottle::new()),
            events: tx,
            started_at: util::now_millis(),
            last_run_finished_at: RwLock::new(None),
            active_runs: RwLock::new(0),
            orchestrator,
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

async fn healthz(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let active = *state.active_runs.read().await;
    let last = *state.last_run_finished_at.read().await;
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "active_runs": active,
        "last_run_finished_at": last,
    }))
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .with_state(state.clone())
        .merge(web::router(state.clone()))
        .merge(api::router(state))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("RUST_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    let config = Config::parse();
    std::fs::create_dir_all(&config.data_dir)?;
    let db = db::Db::open(&config.data_dir.join("validator.db"))?;
    db.with(|c| seed::seed_if_empty(c, util::now_millis()))?;
    // Authentication is opt-in (§12 revised): without --admin-password the
    // admin panel is fully open and no credential material is created at all.
    // With it, the given password is re-installed as authoritative on every
    // boot (operator-supplied, so no forced change) and any previously chosen
    // password is replaced.
    if config.auth_enabled() {
        let pw = config.admin_password.clone();
        db.with(move |c| auth::install_startup_password(c, &pw))?;
        info!("admin authentication enabled via --admin-password");
    } else {
        info!("admin authentication disabled; /admin is open (set --admin-password to enable)");
    }
    let (events_tx, _rx) = broadcast::channel::<String>(256);
    let orch_config = runner::orchestrator::OrchestratorConfig {
        events: Some(events_tx.clone()),
        ..runner::orchestrator::OrchestratorConfig::default()
    };
    let tap_db = Arc::new(db::Db::open(&config.data_dir.join("validator.db"))?);
    let (tap, _tap_handle) = runner::tap::Tap::start(tap_db).await?;
    tracing::info!(port = tap.port(), "tap listener started");
    let mut orch = runner::orchestrator::Orchestrator::new(
        Arc::new(db::Db::open(&config.data_dir.join("validator.db"))?),
        config.data_dir.clone(),
        orch_config,
    );
    orch.set_tap(tap);
    let orchestrator = Arc::new(orch);
    let state = AppState::new(db, config.clone(), orchestrator, events_tx);

    let cancel = runner::orchestrator::CancellationToken::new();
    let worker_handle = state.orchestrator.spawn_worker(cancel.clone());

    let scheduler = Arc::new(scheduler::Scheduler::new(
        state.db.clone(),
        state.orchestrator.clone(),
        scheduler::SchedulerConfig {
            tick_interval: std::time::Duration::from_secs(60),
            auto_cooldown: std::time::Duration::from_secs(24 * 3600),
            clock: Arc::new(scheduler::SystemClock),
        },
    ));
    scheduler.start(cancel.clone());

    let (reconcile_stop_tx, reconcile_stop_rx) = tokio::sync::watch::channel(false);
    reconcile::spawn_worker(state.db.clone(), reconcile_stop_rx);

    let app = build_router(state);
    let addr: SocketAddr = config.listen.parse().context("listen address")?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(%addr, "tokenswitch-validator listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Shutdown cascade. HTTP connections have drained; now stop the machinery
    // behind them. The cancellation token reaches the orchestrator worker
    // (killing any in-flight agent CLI child processes) and the scheduler.
    // Everything is bounded: a wedged blocking task must not turn Ctrl+C into
    // an immortal process, so after the grace window we exit explicitly rather
    // than trusting runtime drop to finish every orphan.
    info!("shutdown signal received; stopping workers");
    cancel.cancel();
    let _ = reconcile_stop_tx.send(true);
    if tokio::time::timeout(std::time::Duration::from_secs(10), worker_handle)
        .await
        .is_err()
    {
        tracing::warn!("orchestrator worker did not stop within 10s; forcing exit");
    }
    std::process::exit(0);
}

async fn shutdown_signal() {
    // Each signal source lives in its own task: a registration problem in one
    // (e.g. SIGINT inherited as SIG_IGN from a shell background job, which
    // tokio will not override) must never take the others down with it.
    let fired = std::sync::Arc::new(tokio::sync::Notify::new());

    let ctrl_c_armed = fired.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        ctrl_c_armed.notify_one();
    });

    #[cfg(unix)]
    {
        let term_armed = fired.clone();
        tokio::spawn(async move {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut stream) => {
                    stream.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
            term_armed.notify_one();
        });
    }

    fired.notified().await;
}
