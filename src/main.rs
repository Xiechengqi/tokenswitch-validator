use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches};
use tokenswitch_validator::{build_router, runner, Config, Runtime};
use tracing::info;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("RUST_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    let matches = Config::command().get_matches();
    let config = Config::from_arg_matches(&matches)?;
    if matches.value_source("data_dir") == Some(clap::parser::ValueSource::DefaultValue)
        && !config.data_dir.join("validator.db").try_exists()?
        && std::path::Path::new("data/validator.db").try_exists()?
    {
        anyhow::bail!("发现旧库 data/validator.db。请指定 --data-dir ./data 继续使用旧库，或显式指定 --data-dir {} 初始化新库。",config.data_dir.display());
    }
    let addr = config
        .listen
        .parse::<std::net::SocketAddr>()
        .context("listen address")?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let Runtime {
        tap_handle,
        installation_lock: _lock,
        app: state,
        cancel,
        worker: worker_handle,
        stop_reconcile: reconcile_stop_tx,
    } = tokenswitch_validator::start(config, addr).await?;
    spawn_signal_watchers(state.shutdown.clone());
    spawn_shutdown_watchdog(state.shutdown.clone());

    let drain_on = state.shutdown.clone();
    tokenswitch_validator::ops::listen(state.clone()).await?;
    let app = build_router(state);

    info!(%addr, "tokenswitch-validator listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move { drain_on.cancelled().await })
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
    tap_handle.stop().await;
    std::process::exit(0);
}

/// Arm the shutdown token from every termination source. Each source lives in
/// its own task: a registration problem in one (e.g. SIGINT inherited as
/// SIG_IGN from a shell background job, which tokio will not override) must
/// never take the others down with it.
fn spawn_signal_watchers(shutdown: runner::orchestrator::CancellationToken) {
    let ctrl_c = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        ctrl_c.cancel();
    });

    #[cfg(unix)]
    {
        tokio::spawn(async move {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut stream) => {
                    stream.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
            shutdown.cancel();
        });
    }
}

/// The grace cascade is bounded at every step — except connection draining
/// itself, which depends on in-flight requests finishing. A response type we
/// add tomorrow could wedge it again (a forgotten infinite stream, a slow
/// client), so the watchdog is the independent hard stop: once shutdown is
/// requested the process exits no later than the grace window, however far
/// the cascade got.
fn spawn_shutdown_watchdog(shutdown: runner::orchestrator::CancellationToken) {
    tokio::spawn(async move {
        shutdown.cancelled().await;
        tokio::time::sleep(std::time::Duration::from_secs(12)).await;
        tracing::warn!("graceful shutdown did not finish within 12s; forcing exit");
        std::process::exit(1);
    });
}
