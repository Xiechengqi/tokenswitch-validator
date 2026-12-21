//! Automatic scheduling: timed daily runs, version checks and stale revalidation (M4, PLAN §4.2 `scheduler`).
//!
//! The scheduler is a background Tokio task. Every tick it re-reads the
//! `settings` table, so admin edits apply on the next cycle without a restart
//! ("hot config"). It never executes cells itself; it only enqueues
//! `CellRunRequest`s into the shared [`Orchestrator`] queue, exactly like the
//! manual run buttons do, but with the `schedule` / `stale` /
//! `version_change` triggers the `runs` table reserves for automation.
//!
//! Scheduling semantics, per PLAN §5/§6.2/§6.10, G5 and S4.1:
//!
//! - **Timed run (定时运行)**: when `schedule` is `daily@HH:MM` (machine-local
//!   time), all runnable cells of every inference-enabled environment are
//!   enqueued once per local day, at or after that time, except cells already
//!   running or exercised inside the cooldown window. The firing day number is
//!   persisted in the `settings` table, so a process restart cannot fire the
//!   same day twice and a missed day is never replayed in bulk.
//! - **Version check (版本检查)**: every `version_check_interval_mins` each
//!   enabled agent binary is re-detected (`binary --version` plus sha256, per
//!   §6.10). When the fingerprint changes and `auto_run_on_version_change` is
//!   on, the agent's runnable cells are enqueued once with the
//!   `version_change` trigger. The edge-triggered nature of a version change
//!   is itself the frequency guardrail for this path.
//! - **Stale revalidation (到期复验)**: every tick, cells whose latest result
//!   is stale under [`matrix::is_stale_result`] (older than `stale_after_days`
//!   or version-mismatched) — and cells that never ran at all — are enqueued
//!   with the `stale` trigger. Continuous revalidation is what keeps the
//!   matrix self-sustaining (G5); `stale_after_days` matches the contract
//!   revalidation period.
//! - **Master switch (总开关)**: while `paused` is set the whole tick is a
//!   no-op; nothing new is scheduled (§6.2). Cells already running finish on
//!   their own, which is the runner's business, not this module's.
//! - **Native pairs only (原生搭配)**: automatic execution is restricted to
//!   cells where the agent is the provider's own product CLI, derived by name
//!   (`matrix::is_native_pair` — `claude_oauth` × `claude-code`, `codex_oauth`
//!   × `codex`, …). Cross-product cells never auto-run, however they are
//!   manually startable. Native pairs are enrolled by default; a
//!   `cell_controls` row with `auto_enabled = false` is the operator's
//!   per-cell opt-out.
//! - **Avoidance (防重入/避让)**: a cell whose latest result row is still
//!   queued/running is never re-enqueued, and neither is a cell this process
//!   already auto-enqueued that has not started yet.
//! - **Frequency guardrail (频率护栏)**: a cell is never stale-enqueued twice
//!   within `auto_cooldown` (default 24 h). The window is measured from the
//!   newest result row in the database, so it survives restarts; it only ever
//!   binds when a run produces evidence that is itself immediately stale
//!   again (classically a broken binary failing version detection).
//! - **Budget guardrail (预算护栏)**: automatic enqueueing stops for the day
//!   once the invocation estimate would exceed `daily_invocation_budget`
//!   (orchestrator scope note: retries and budgets belong to the
//!   scheduler/planner layer). `multi_turn` counts double per attempt and the
//!   worst-case retry multiplier is applied, per §6.2.
//! - **Disk guardrail**: no automatic cells are enqueued while free disk on
//!   the data directory is below `min_free_disk_mb` (§6.1/§13.3).
//!
//! Audit: every batch that actually enqueues cells writes one `audit_log` row
//! per environment with action `schedule_batch`; the JSON detail carries only
//! ids, versions and counts — never keys or URLs (§5 audit_log, §6.11).

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use crate::db::Db;
use crate::matrix::{self, CellAvailability};
use crate::models::{
    Agent, CellResult, Environment, Provider, Scenario, Settings, Target, Trigger,
};
use crate::runner::orchestrator::{CancellationToken, CellRunRequest, Orchestrator};

use crate::store;
use crate::util;

const MILLIS_PER_DAY: i64 = 24 * 60 * 60 * 1000;
const MILLIS_PER_MINUTE: i64 = 60 * 1000;

/// Settings key recording the local day number of the last daily fire.
/// Internal bookkeeping: unknown settings keys are preserved untouched by
/// `load_settings`, so this rides the existing table without a migration.
const LAST_DAILY_FIRE_KEY: &str = "scheduler_last_daily_fire";

/// Hard upper bound for entries in the pending-auto memory. Anything older
/// either started long ago (and shows up in the database) or was dropped by a
/// dead worker; forgetting it lets the scan retry much later rather than
/// never.
const PENDING_TTL_MS: i64 = 48 * 60 * 60 * 1000;

/// Time source, injected so tests can control both the wall clock and the
/// machine-local civil time without touching the real clock or timezone.
pub trait Clock: Send + Sync {
    fn now_millis(&self) -> i64;
    /// Local civil time for `millis`: a monotonically increasing day number
    /// and the minute of the local day (0..=1439). DST transitions simply
    /// shift the minute sequence; comparisons only ever use equality on the
    /// day and `>=` on the minute, both of which stay correct.
    fn local_time(&self, millis: i64) -> (i64, u32);
    /// Epoch millis of the most recent local midnight before `millis`.
    fn local_day_start_millis(&self, millis: i64) -> i64;
}

/// Production clock: the machine's own clock and local timezone, exactly what
/// §5 means by "执行机本地时间" for `daily@HH:MM`.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_millis(&self) -> i64 {
        util::now_millis()
    }

    fn local_time(&self, millis: i64) -> (i64, u32) {
        use chrono::{Datelike, Timelike};
        let utc = chrono::DateTime::from_timestamp_millis(millis)
            .unwrap_or_else(|| chrono::DateTime::from_timestamp_millis(0).expect("epoch exists"));
        let local = utc.with_timezone(&chrono::Local);
        (
            local.date_naive().num_days_from_ce() as i64,
            local.hour() * 60 + local.minute(),
        )
    }

    fn local_day_start_millis(&self, millis: i64) -> i64 {
        let utc = chrono::DateTime::from_timestamp_millis(millis)
            .unwrap_or_else(|| chrono::DateTime::from_timestamp_millis(0).expect("epoch exists"));
        let local = utc.with_timezone(&chrono::Local);
        let midnight = local
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("midnight exists");
        let resolved = midnight
            .and_local_timezone(chrono::Local)
            .earliest()
            .map(|dt| dt.timestamp_millis());
        // A skipped local midnight happens in a handful of zones on DST
        // transitions; degrading to UTC-midnight maths for that single day is
        // preferable to panicking a background task.
        resolved.unwrap_or(millis - millis.rem_euclid(MILLIS_PER_DAY))
    }
}

/// Static scheduler configuration. Everything the operator can tune at
/// runtime lives in the `settings` table instead and is re-read every tick.
pub struct SchedulerConfig {
    /// Pause between two ticks. One minute is fine-grained enough for
    /// `daily@HH:MM` and cheap enough for the read-only scans.
    pub tick_interval: Duration,
    /// Minimum spacing between two automatic enqueues of the same cell; also
    /// the frequency guardrail of G5. Default 24 h.
    pub auto_cooldown: Duration,
    /// Clock implementation. `Arc<SystemClock>` in production.
    pub clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for SchedulerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchedulerConfig")
            .field("tick_interval", &self.tick_interval)
            .field("auto_cooldown", &self.auto_cooldown)
            .finish_non_exhaustive()
    }
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            tick_interval: Duration::from_secs(60),
            auto_cooldown: Duration::from_secs(24 * 60 * 60),
            clock: Arc::new(SystemClock),
        }
    }
}

/// Parse the `schedule` setting: `off` (or anything unparseable) disables the
/// timed run; `daily@HH:MM` yields `(hour, minute)` with `hour < 24` and
/// `minute < 60`. Anything malformed is rejected so a typo can never silently
/// arm or multiply the schedule.
pub fn parse_daily_schedule(raw: &str) -> Option<(u32, u32)> {
    let spec = raw.trim();
    let time = spec.strip_prefix("daily@")?;
    let (hour, minute) = time.split_once(':')?;
    if hour.len() > 2 || minute.len() != 2 {
        return None;
    }
    let hour: u32 = hour.parse().ok()?;
    let minute: u32 = minute.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// Anti-diagonal enumeration of a `rows × cols` grid: positions are grouped by
/// `row + col` so consecutive cells almost always differ in both coordinates.
/// This is the (Agent, 供应商) diagonal interleave of §6.2, applied to one
/// enqueue batch so concurrently running slots land on different agents and
/// different targets.
pub fn diagonal_positions(rows: usize, cols: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(rows.saturating_mul(cols));
    if rows == 0 || cols == 0 {
        return out;
    }
    for sum in 0..(rows + cols - 1) {
        for row in 0..rows {
            if sum < row {
                break;
            }
            let col = sum - row;
            if col < cols {
                out.push((row, col));
            }
        }
    }
    out
}

/// Worst-case invocation cost of one cell, per §6.2: every CLI start counts
/// once, a multi-turn continuation counts twice, and an inconclusive attempt
/// may be retried up to `retry_on_error` extra times.
pub(crate) fn estimate_cell_invocations(scenarios: &[Scenario], retry_on_error: i64) -> i64 {
    let attempts_per_scenario = 1 + retry_on_error.max(0);
    let per_attempt: i64 = scenarios
        .iter()
        .map(|scenario| match scenario {
            Scenario::MultiTurn => 2,
            Scenario::Basic | Scenario::Tool => 1,
        })
        .sum();
    per_attempt.saturating_mul(attempts_per_scenario)
}

/// Whether one cell is due for stale-triggered automatic revalidation.
///
/// `latest` is the newest result row of the cell. A cell is due when it is
/// runnable and either never ran or its newest evidence is stale under
/// [`matrix::is_stale_result`], unless the row is still active (avoidance) or
/// was created inside the cooldown window (frequency guardrail). The Router
/// version input is empty because reading it is an M3 concern; an empty input
/// can never make a result stale, so this is conservative, never aggressive.
fn is_stale_due(
    runnable: bool,
    latest: Option<&CellResult>,
    agent: &Agent,
    settings: &Settings,
    now: i64,
    cooldown_ms: i64,
) -> bool {
    if !runnable {
        return false;
    }
    let Some(latest) = latest else {
        return true;
    };
    if latest.status.is_active() {
        return false;
    }
    if !matrix::staleness_reasons(latest, agent, settings, "", now)
        .iter()
        .any(|reason| {
            settings.auto_run_on_version_change || matches!(reason, matrix::StaleReason::Age { .. })
        })
    {
        return false;
    }
    now.saturating_sub(latest.created_at) >= cooldown_ms
}

type CellKey = (i64, i64, i64); // (environment_id, agent_id, provider_id)

/// One tick's worth of loaded state: the cross-environment rows every
/// scheduling decision needs, read once so the whole cycle is consistent.
struct Snapshot {
    contexts: HashMap<CellKey, String>,
    settings: Settings,
    environments: Vec<Environment>,
    agents: Vec<Agent>,
    providers: Vec<Provider>,
    targets: Vec<Target>,
    /// Explicit per-cell automation states, keyed like [`CellKey`]. Absence
    /// means the native-pair default applies: native pairs are enrolled,
    /// non-native pairs never auto-run. A stored `false` is the operator's
    /// per-cell opt-out.
    auto_states: HashMap<(i64, i64, i64), bool>,
    /// Latest result row per cell, keyed the same way as [`CellKey`].
    latest: HashMap<CellKey, CellResult>,
    invocations_used_today: i64,
    last_daily_fire: String,
}

/// Outcome of one scheduler cycle. Returned by [`Scheduler::tick`] and mainly
/// useful for tests and structured logging.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub paused: bool,
    pub disk_blocked: bool,
    pub version_checked: usize,
    pub machines_scanned: usize,
    pub router_synced: usize,
    pub version_changed: usize,
    pub daily_fired: bool,
    pub enqueued: usize,
    pub budget_blocked: usize,
}

/// The automatic scheduler. Cheap to construct; the real work happens in
/// [`Scheduler::run`], driven once per minute by default.
pub struct Scheduler {
    db: Arc<Db>,
    orchestrator: Arc<Orchestrator>,
    config: SchedulerConfig,
    /// Cells this process auto-enqueued that have not been observed starting
    /// yet, mapped to their enqueue time. This is the exactly-once mechanism
    /// covering the in-memory queue wait: the database knows a cell only once
    /// its run actually starts and writes the initial rows. Entries are
    /// garbage-collected when the run shows up or after a hard TTL.
    pending_auto: StdMutex<HashMap<CellKey, i64>>,
    /// Shared application state for the resource-refresh phase; `None` in
    /// scheduler unit tests, which exercise matrix scheduling only.
    app: Option<Arc<crate::AppState>>,
}

impl Scheduler {
    pub fn new(
        db: impl Into<Arc<Db>>,
        orchestrator: Arc<Orchestrator>,
        config: SchedulerConfig,
    ) -> Self {
        Self {
            db: db.into(),
            orchestrator,
            config,
            pending_auto: StdMutex::new(HashMap::new()),
            app: None,
        }
    }

    /// Attach the shared application state, enabling the resource-refresh
    /// phase (periodic machine scans and Router share syncs). Tests that
    /// exercise only matrix scheduling leave it unset; the phase then no-ops.
    pub fn with_app(mut self, app: Arc<crate::AppState>) -> Self {
        self.app = Some(app);
        self
    }

    /// Spawn the scheduler loop on the current Tokio runtime. The task exits
    /// cleanly when `cancellation` is requested; a tick already in progress
    /// finishes first (ticks are bounded: database reads plus `--version`
    /// probes of at most 15 s each).
    pub fn start(
        self: &Arc<Self>,
        cancellation: CancellationToken,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let scheduler = Arc::clone(self);
        tokio::spawn(async move { scheduler.run(cancellation).await })
    }

    /// The scheduling loop: tick immediately (catching up anything missed
    /// while the process was down), then once per `tick_interval`.
    pub async fn run(&self, cancellation: CancellationToken) -> Result<()> {
        loop {
            if cancellation.is_cancelled() {
                return Ok(());
            }
            match self.tick().await {
                Ok(report) => {
                    if report.enqueued > 0 || report.version_changed > 0 {
                        tracing::info!(
                            enqueued = report.enqueued,
                            version_changed = report.version_changed,
                            daily_fired = report.daily_fired,
                            budget_blocked = report.budget_blocked,
                            "scheduler tick"
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "scheduler tick failed");
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(self.config.tick_interval) => {}
                _ = cancellation.cancelled() => return Ok(()),
            }
        }
    }

    async fn db_call<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.with(f))
            .await
            .context("scheduler db task join")?
    }

    /// Execute one scheduling cycle. Settings are re-read here, so every
    /// configuration change applies from the next tick onward.
    pub async fn tick(&self) -> Result<TickReport> {
        let now = self.config.clock.now_millis();
        let root = self.orchestrator.data_dir().to_owned();
        let db = self.db.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || crate::retention::sweep(&db, &root, now)).await?
        {
            tracing::warn!(%error,"artifact maintenance failed");
        }
        let report = self.tick_inner().await?;
        let reason = if report.disk_blocked {
            "磁盘空间不足，已暂停新增任务"
        } else if report.budget_blocked > 0 {
            "今日剩余预算不足，部分任务未排队"
        } else {
            ""
        };
        self.db_call(move |conn| {
            if store::get_setting(conn, "scheduler_pause_reason")?.unwrap_or_default() != reason {
                store::set_setting(conn, "scheduler_pause_reason", reason)?;
            }
            Ok(())
        })
        .await?;
        Ok(report)
    }

    async fn tick_inner(&self) -> Result<TickReport> {
        let now = self.config.clock.now_millis();
        let (_, minute_of_day) = self.config.clock.local_time(now);
        let day_start = self.config.clock.local_day_start_millis(now);
        let mut report = TickReport::default();

        if self
            .orchestrator
            .maintenance
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(report);
        }
        let mut snapshot = self.load_snapshot(day_start).await?;
        let settings = snapshot.settings.clone();

        // Resource refresh runs before the master-switch gate: machine scans
        // and Router share syncs are read-only inventory discovery, not test
        // execution. An operator who paused automatic test runs still wants
        // share cards and machine CLIs fresh for manual work; the phase has
        // its own switch for fleets that must stay fully silent.
        if settings.resource_sync_enabled {
            if let Some(app) = self.app.clone() {
                let interval_ms = settings
                    .version_check_interval_mins
                    .max(1)
                    .saturating_mul(MILLIS_PER_MINUTE);
                self.refresh_machines(&app, interval_ms, now, &mut report)
                    .await;
                self.refresh_router_shares(&app, interval_ms, now, &mut report)
                    .await;
                snapshot = self.load_snapshot(day_start).await?;
                if app.service_action.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(report);
                }
            }
        }

        let settings = snapshot.settings.clone();
        // 总开关: paused means the whole cycle is a no-op (§6.2).
        if settings.paused {
            report.paused = true;
            return Ok(report);
        }

        // Disk guardrail: low water means no new runs at all (§6.1/§13.3).
        if let Some(free_mb) = free_disk_mb(self.orchestrator.data_dir()) {
            if free_mb < settings.min_free_disk_mb.max(0) as u64 {
                tracing::warn!(
                    free_mb,
                    min_free_disk_mb = settings.min_free_disk_mb,
                    "scheduler skipping cycle: free disk below minimum"
                );
                report.disk_blocked = true;
                return Ok(report);
            }
        }

        self.gc_pending_auto(&snapshot, now);
        let scenarios = if settings.default_scenarios.is_empty() {
            Scenario::ALL.to_vec()
        } else {
            settings.default_scenarios.clone()
        };
        let cooldown_ms = self.config.auto_cooldown.as_millis().min(i64::MAX as u128) as i64;
        let mut budget_used = snapshot.invocations_used_today;
        let budget = settings.daily_invocation_budget;
        let cell_cost = estimate_cell_invocations(&scenarios, settings.retry_on_error);

        // Phase 1: version checks. They come first so a version-change
        // revalidation is enqueued before the stale scan computes due-ness,
        // keeping each cell in exactly one batch per tick.
        let interval_ms = settings
            .version_check_interval_mins
            .max(1)
            .saturating_mul(MILLIS_PER_MINUTE);
        let agents_to_check: Vec<Agent> = snapshot
            .agents
            .iter()
            .filter(|agent| agent.enabled)
            .filter(|agent| match agent.version_checked_at {
                None => true,
                Some(checked_at) => now.saturating_sub(checked_at) >= interval_ms,
            })
            .cloned()
            .collect();
        for agent in agents_to_check {
            let _guard = if let Some(app) = &self.app {
                let Ok(guard) = app.begin_import().await else {
                    return Ok(report);
                };
                Some(guard)
            } else {
                None
            };
            let id = agent.id;
            // A scan or detach may have replaced the placement since this tick started.
            let Some(current) = self.db_call(move |c| store::get_agent(c, id)).await? else {
                continue;
            };
            if !current.enabled || current.binary_path != agent.binary_path {
                continue;
            }
            report.version_checked += 1;
            let machine = self
                .db_call(move |conn| store::machine_for_agent(conn, id))
                .await?;
            match crate::runner::orchestrator::detect_agent_version(&agent, machine.as_ref()).await
            {
                Ok(detected) => {
                    let changed = detected.version != agent.last_version
                        || detected.binary_sha256 != agent.last_binary_sha256;
                    self.persist_detected_version(agent.id, &detected, now)
                        .await?;
                    if changed {
                        report.version_changed += 1;
                        tracing::info!(
                            agent = %agent.key,
                            version = %detected.version,
                            "agent version change detected"
                        );
                        // Later phases of this tick must compare evidence
                        // against the NEW fingerprint; refresh the snapshot
                        // copy in place.
                        if let Some(row) = snapshot.agents.iter_mut().find(|row| row.id == agent.id)
                        {
                            row.last_version = detected.version.clone();
                            row.last_binary_sha256 = detected.binary_sha256.clone();
                            row.version_checked_at = Some(now);
                        }
                        if settings.auto_run_on_version_change {
                            let enqueued = self
                                .fire_batch(
                                    &snapshot,
                                    &scenarios,
                                    now,
                                    cooldown_ms,
                                    &mut budget_used,
                                    budget,
                                    cell_cost,
                                    Trigger::VersionChange,
                                    Some(agent.id),
                                    &mut report,
                                )
                                .await?;
                            if enqueued > 0 {
                                tracing::info!(
                                    agent = %agent.key,
                                    enqueued,
                                    "version-change revalidation enqueued"
                                );
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        agent = %agent.key,
                        error = %error,
                        "agent version detection failed"
                    );
                    // Record the check attempt itself: without this a broken
                    // binary would be re-probed every single tick, serializing
                    // up to 15 s of timeout into every cycle.
                    self.mark_version_checked(agent.id, now).await?;
                }
            }
        }

        // Phase 2: the timed daily run. Fire at most once per local day, at or
        // after the configured time; the firing day is persisted so restarts
        // cannot double-fire and missed days are not replayed in bulk.
        if let Some((hour, minute)) = parse_daily_schedule(&settings.schedule) {
            let target_minute = hour * 60 + minute;
            let (day_number, _) = self.config.clock.local_time(now);
            let already_fired =
                snapshot.last_daily_fire.trim().parse::<i64>().ok() == Some(day_number);
            if minute_of_day >= target_minute && !already_fired {
                report.daily_fired = true;
                let enqueued = self
                    .fire_batch(
                        &snapshot,
                        &scenarios,
                        now,
                        cooldown_ms,
                        &mut budget_used,
                        budget,
                        cell_cost,
                        Trigger::Schedule,
                        None,
                        &mut report,
                    )
                    .await?;
                self.persist_last_daily_fire(day_number).await?;
                tracing::info!(enqueued, "daily scheduled run fired");
            }
        }

        // Phase 3: stale revalidation scan.
        self.fire_batch(
            &snapshot,
            &scenarios,
            now,
            cooldown_ms,
            &mut budget_used,
            budget,
            cell_cost,
            Trigger::Stale,
            None,
            &mut report,
        )
        .await?;

        Ok(report)
    }

    async fn load_snapshot(&self, day_start: i64) -> Result<Snapshot> {
        self.db_call(move |conn| {
            let settings = store::load_settings(conn)?;
            let environments = store::list_environments(conn)?;
            let agents = store::list_agents(conn)?;
            let providers = store::list_providers(conn)?;
            let targets = store::list_targets(conn)?;
            let mut latest = HashMap::new();
            let mut auto_states = HashMap::new();
            for environment in &environments {
                for ((agent_id, provider_id), enabled) in
                    store::cell_auto_states(conn, environment.id)?
                {
                    auto_states.insert((environment.id, agent_id, provider_id), enabled);
                }
                for result in store::latest_cell_results(conn, environment.id)? {
                    latest.insert(
                        (environment.id, result.agent_id, result.provider_id),
                        result,
                    );
                }
            }
            // Every started attempt is one CLI invocation; multi-turn
            // continuations count double (§6.2). `attempts` is exact even for
            // zero-attempt rows, which contribute nothing.
            let invocations_used_today: i64 = conn.query_row(
                "SELECT coalesce(sum(units),0) FROM invocation_debits WHERE at>=?1",
                [day_start],
                |row| row.get(0),
            )?;
            let last_daily_fire =
                store::get_setting(conn, LAST_DAILY_FIRE_KEY)?.unwrap_or_default();
            let contexts = conn
                .prepare(
                    "SELECT environment_id,agent_id,provider_id,context FROM execution_contexts",
                )?
                .query_map([], |r| Ok(((r.get(0)?, r.get(1)?, r.get(2)?), r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(Snapshot {
                contexts,
                settings,
                environments,
                agents,
                providers,
                targets,
                auto_states,
                latest,
                invocations_used_today,
                last_daily_fire,
            })
        })
        .await
    }

    /// Scan due machines over SSH and apply discoveries to the agent roster.
    /// One bad machine never blocks the others; failures are recorded as the
    /// machine's scan status so the UI shows what happened.
    async fn refresh_machines(
        &self,
        app: &Arc<crate::AppState>,
        interval_ms: i64,
        now: i64,
        report: &mut TickReport,
    ) {
        let Ok(_guard) = app.begin_import().await else {
            return;
        };
        let machines = match self.db_call(crate::store::list_machines).await {
            Ok(machines) => machines,
            Err(error) => {
                tracing::warn!(error = %error, "resource refresh: list machines failed");
                return;
            }
        };
        for machine in machines {
            let due = match machine.last_scan_at {
                None => true,
                Some(scanned_at) => now.saturating_sub(scanned_at) >= interval_ms,
            };
            if !due {
                continue;
            }
            report.machines_scanned += 1;
            match crate::machines::scan_machine(&machine).await {
                Ok(scan) => {
                    let scan_json =
                        serde_json::to_string(&scan).unwrap_or_else(|_| "{}".to_string());
                    let count = scan.agents.len();
                    let machine_id = machine.id;
                    let applied = app
                        .db(move |conn| {
                            crate::store::update_machine_scan(
                                conn, machine_id, "ok", &scan_json, now,
                            )?;
                            crate::machines::apply_scan_to_agents(conn, machine_id, &scan, now)
                        })
                        .await;
                    match applied {
                        Ok(applied) => {
                            tracing::info!(
                                machine = %machine.ip,
                                count,
                                applied,
                                "resource refresh: machine scanned"
                            );
                            self.write_audit(
                                "machine_auto_scanned",
                                serde_json::json!({"machine": machine.ip, "agents_discovered": count, "applied": applied}),
                                now,
                            )
                            .await;
                        }
                        Err(error) => {
                            tracing::warn!(machine = %machine.ip, error = %error, "resource refresh: apply scan failed");
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(machine = %machine.ip, error = %error, "resource refresh: machine scan failed");
                    let machine_id = machine.id;
                    let detail = format!("{error:#}");
                    let _ = app
                        .db(move |conn| {
                            crate::store::update_machine_scan(
                                conn, machine_id, "error", &detail, now,
                            )
                        })
                        .await;
                }
            }
        }
    }

    /// Re-sync Router share cards for every environment that holds a refresh
    /// session and is due. Rotation and persistence semantics are exactly
    /// those of the manual button — the same import pipeline runs.
    async fn refresh_router_shares(
        &self,
        app: &Arc<crate::AppState>,
        interval_ms: i64,
        now: i64,
        report: &mut TickReport,
    ) {
        let Ok(_guard) = app.begin_import().await else {
            return;
        };
        let environments = match self.db_call(crate::store::list_environments).await {
            Ok(envs) => envs,
            Err(error) => {
                tracing::warn!(error = %error, "resource refresh: list environments failed");
                return;
            }
        };
        let web_state = crate::web::WebState { app: app.clone() };
        for env in environments {
            if env.router_url.trim().is_empty() {
                continue;
            }
            let env_id = env.id;
            let has_session = match app
                .db(move |conn| {
                    crate::store::get_setting(
                        conn,
                        &crate::web::crud::router_refresh_token_key(env_id),
                    )
                })
                .await
            {
                Ok(token) => token.map(|t| !t.trim().is_empty()).unwrap_or(false),
                Err(_) => false,
            };
            if !has_session {
                continue;
            }
            let last_sync = match app
                .db(move |conn| {
                    crate::store::get_setting(
                        conn,
                        &crate::web::crud::router_last_sync_at_key(env_id),
                    )
                })
                .await
            {
                Ok(raw) => raw
                    .and_then(|value| value.trim().parse::<i64>().ok())
                    .unwrap_or(0),
                Err(_) => 0,
            };
            if last_sync > 0 && now.saturating_sub(last_sync) < interval_ms {
                continue;
            }
            match crate::web::crud::connect_and_import_with_refresh(&web_state, env_id).await {
                Ok(import) => {
                    report.router_synced += 1;
                    crate::web::crud::record_router_sync(
                        &web_state,
                        env_id,
                        "ok",
                        "定时自动获取成功",
                    )
                    .await;
                    tracing::info!(
                        env = %env.slug,
                        created = import.cards_created,
                        updated = import.cards_updated,
                        "resource refresh: router shares synced"
                    );
                    self.write_audit(
                        "environment_router_auto_synced",
                        serde_json::json!({"environment": env.slug, "cards_created": import.cards_created, "cards_updated": import.cards_updated, "targets_refreshed": import.targets_refreshed, "skipped": import.skipped.len()}),
                        now,
                    )
                    .await;
                }
                Err(error) => {
                    crate::web::crud::record_router_sync(
                        &web_state,
                        env_id,
                        "error",
                        "定时自动获取失败；详情见审计日志",
                    )
                    .await;
                    tracing::warn!(env = %env.slug, error = %format!("{error:#}"), "resource refresh: router sync failed");
                    self.write_audit(
                        "environment_router_auto_sync_failed",
                        serde_json::json!({"environment": env.slug, "error": format!("{error:#}")}),
                        now,
                    )
                    .await;
                }
            }
        }
    }

    fn gc_pending_auto(&self, snapshot: &Snapshot, now: i64) {
        let Ok(mut pending) = self.pending_auto.lock() else {
            return;
        };
        pending.retain(|key, enqueued_at| {
            if now.saturating_sub(*enqueued_at) >= PENDING_TTL_MS {
                return false;
            }
            match snapshot.latest.get(key) {
                Some(latest) => latest.created_at < *enqueued_at,
                None => true,
            }
        });
    }

    fn pending_contains(&self, key: &CellKey) -> bool {
        self.pending_auto
            .lock()
            .map(|pending| pending.contains_key(key))
            .unwrap_or(false)
    }

    fn pending_insert(&self, key: CellKey, now: i64) {
        if let Ok(mut pending) = self.pending_auto.lock() {
            pending.insert(key, now);
        }
    }

    /// Enqueue one batch of due cells across every inference-enabled
    /// environment, in per-environment diagonal order, writing one audit row
    /// per environment that received cells. Returns the number enqueued.
    ///
    /// `only_agent` restricts the batch to one agent row (version-change
    /// revalidation of "该行", the row whose binary changed).
    #[allow(clippy::too_many_arguments)]
    async fn fire_batch(
        &self,
        snapshot: &Snapshot,
        scenarios: &[Scenario],
        now: i64,
        cooldown_ms: i64,
        budget_used: &mut i64,
        budget: i64,
        cell_cost: i64,
        trigger: Trigger,
        only_agent: Option<i64>,
        report: &mut TickReport,
    ) -> Result<usize> {
        let mut total_enqueued = 0;
        for environment in snapshot
            .environments
            .iter()
            .filter(|environment| environment.allow_inference)
        {
            let due = self.due_cells_for_environment(
                environment,
                snapshot,
                trigger,
                only_agent,
                now,
                cooldown_ms,
            );
            if due.is_empty() {
                continue;
            }
            let mut enqueued_here = 0;
            let mut blocked_here = 0;
            for (agent_id, provider_id) in due {
                // 预算护栏: stop the batch once the worst-case estimate would
                // push today over budget. A non-positive budget blocks all
                // automatic spending.
                if budget_used.saturating_add(cell_cost) > budget {
                    blocked_here += 1;
                    continue;
                }
                let job =
                    CellRunRequest::new(environment.id, agent_id, provider_id, scenarios.to_vec())
                        .with_trigger(trigger)
                        .with_context(
                            snapshot
                                .contexts
                                .get(&(environment.id, agent_id, provider_id))
                                .cloned()
                                .unwrap_or_default(),
                        );
                if let Err(error) = self
                    .orchestrator
                    .enqueue_for_day(job, self.config.clock.local_day_start_millis(now))
                {
                    tracing::warn!(error = %error, "scheduler failed to enqueue cell");
                    continue;
                }
                self.pending_insert((environment.id, agent_id, provider_id), now);
                *budget_used = budget_used.saturating_add(cell_cost);
                enqueued_here += 1;
                total_enqueued += 1;
            }
            report.enqueued += enqueued_here;
            report.budget_blocked += blocked_here;
            if enqueued_here > 0 {
                self.write_audit(
                    "schedule_batch",
                    json!({
                        "kind": trigger.as_str(),
                        "environment_id": environment.id,
                        "cells": enqueued_here,
                        "budget_blocked": blocked_here,
                        "agent_id": only_agent,
                    }),
                    now,
                )
                .await;
            }
        }
        Ok(total_enqueued)
    }

    /// Compute the due cells of one environment for one trigger, in the §6.2
    /// diagonal order. Availability, recency and frequency rules are exactly
    /// the ones documented on the module: runnable cells only, active rows and
    /// already-enqueued cells skipped.
    fn due_cells_for_environment(
        &self,
        environment: &Environment,
        snapshot: &Snapshot,
        trigger: Trigger,
        only_agent: Option<i64>,
        now: i64,
        cooldown_ms: i64,
    ) -> Vec<(i64, i64)> {
        let agents: Vec<&Agent> = snapshot
            .agents
            .iter()
            .filter(|agent| agent.enabled)
            .filter(|agent| only_agent.map(|id| id == agent.id).unwrap_or(true))
            .collect();
        let providers: Vec<&Provider> = snapshot
            .providers
            .iter()
            .filter(|provider| provider.enabled)
            .collect();
        let targets_by_pair: HashMap<(i64, i64), &Target> = snapshot
            .targets
            .iter()
            .filter(|target| target.environment_id == environment.id)
            .map(|target| ((target.provider_id, target.environment_id), target))
            .collect();

        let mut due_positions: HashSet<(usize, usize)> = HashSet::new();
        for (row, agent) in agents.iter().enumerate() {
            for (col, provider) in providers.iter().enumerate() {
                let target = targets_by_pair.get(&(provider.id, environment.id)).copied();
                let availability = matrix::cell_availability(environment, agent, target);
                if availability != CellAvailability::Runnable {
                    continue;
                }
                let key = (environment.id, agent.id, provider.id);
                // Automatic execution is restricted to native pairs — the
                // provider's own product CLI (see `matrix::is_native_pair`).
                // Cross-product cells never auto-run; they remain manually
                // startable.
                if !matrix::is_native_pair(agent, provider) {
                    continue;
                }
                // Native pairs are enrolled by default; a stored `false` is
                // the operator's explicit per-cell opt-out.
                if snapshot.auto_states.get(&key) == Some(&false) {
                    continue;
                }
                if self.pending_contains(&key) {
                    continue;
                }
                let latest = snapshot.latest.get(&key);
                if latest.map(|cell| cell.status.is_active()).unwrap_or(false) {
                    continue;
                }
                let due = match trigger {
                    // The stale scan is continuous and therefore the only
                    // path applying freshness as a positive requirement plus
                    // the cooldown frequency guardrail: it revalidates cells
                    // that are stale or never ran.
                    Trigger::Stale => {
                        is_stale_due(true, latest, agent, &snapshot.settings, now, cooldown_ms)
                    }
                    // A version change revalidates exactly the evidence the
                    // change expired: cells with no result or a stale one.
                    // Cells already fresh on the new fingerprint stay put.
                    // No cooldown applies — the version edge itself is the
                    // guardrail, and §6.10 wants revalidation promptly.
                    Trigger::VersionChange => match latest {
                        None => true,
                        Some(cell) => {
                            matrix::is_stale_result(cell, agent, &snapshot.settings, "", now)
                        }
                    },
                    // The daily sweep is a full sweep bounded by the cooldown
                    // window: cells exercised within the last `auto_cooldown`
                    // are skipped because their evidence cannot have aged
                    // meaningfully since, which also keeps a straggler queue
                    // from being doubled by the next day's fire.
                    Trigger::Schedule | Trigger::Manual => match latest {
                        None => true,
                        Some(cell) => now.saturating_sub(cell.created_at) >= cooldown_ms,
                    },
                };
                if due {
                    due_positions.insert((row, col));
                }
            }
        }

        diagonal_positions(agents.len(), providers.len())
            .into_iter()
            .filter(|position| due_positions.contains(position))
            .map(|(row, col)| (agents[row].id, providers[col].id))
            .collect()
    }

    /// Persist a freshly detected fingerprint exactly the way the orchestrator
    /// does after manual runs (§6.10): update the agent row, remember the
    /// first sighting of every (version, hash) pair, and bump public revisions
    /// only when the fingerprint actually changed.
    async fn persist_detected_version(
        &self,
        agent_id: i64,
        detected: &crate::runner::version::DetectedVersion,
        now: i64,
    ) -> Result<()> {
        let detected = detected.clone();
        self.db_call(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let (current_version, current_sha): (String, String) = tx.query_row(
                "SELECT last_version, last_binary_sha256 FROM agents WHERE id = ?1",
                [agent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let changed =
                current_version != detected.version || current_sha != detected.binary_sha256;
            tx.execute(
                "UPDATE agents SET last_version = ?2, last_binary_sha256 = ?3, \
                 version_checked_at = ?4, updated_at = ?4 WHERE id = ?1",
                params![agent_id, detected.version, detected.binary_sha256, now],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO agent_versions (agent_id, version, binary_sha256, first_seen_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![agent_id, detected.version, detected.binary_sha256, now],
            )?;
            if changed {
                store::bump_all_revisions(&tx)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Record that a version check was attempted, without touching the
    /// fingerprint. Used after detection failures so a broken binary is
    /// re-probed per interval rather than per tick.
    async fn mark_version_checked(&self, agent_id: i64, now: i64) -> Result<()> {
        self.db_call(move |conn| {
            conn.execute(
                "UPDATE agents SET version_checked_at = ?2 WHERE id = ?1",
                params![agent_id, now],
            )?;
            Ok(())
        })
        .await
    }

    async fn persist_last_daily_fire(&self, day_number: i64) -> Result<()> {
        self.db_call(move |conn| {
            store::set_setting(conn, LAST_DAILY_FIRE_KEY, &day_number.to_string())
        })
        .await
    }

    /// Best-effort audit write, mirroring the web layer's contract: audit
    /// failure never blocks scheduling. Detail is caller-built JSON and must
    /// contain no secrets — ids, versions and counts only.
    async fn write_audit(&self, action: &str, detail: serde_json::Value, now: i64) {
        let action = action.to_string();
        let detail = detail.to_string();
        let result = self
            .db_call(move |conn| {
                conn.execute(
                    "INSERT INTO audit_log (at, actor_ip, action, detail) VALUES (?1, '', ?2, ?3)",
                    params![now, action, detail],
                )?;
                Ok(())
            })
            .await;
        if let Err(error) = result {
            tracing::warn!(error = %error, "scheduler audit log write failed");
        }
    }
}

/// Probe the agent exactly like the orchestrator does before a cell run:
/// render `version_args` with the empty context, fall back to `--version`.
/// Free space of the filesystem holding `path`, in MiB. Unknown on non-unix
/// platforms or when the probe fails; an unknown value never blocks
/// scheduling, matching the "reject new runs" semantics of §6.1 where only a
/// positively low reading matters.
pub(crate) fn free_disk_mb(path: &Path) -> Option<u64> {
    free_disk_mb_impl(path)
}

#[cfg(unix)]
fn free_disk_mb_impl(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    let c_path = std::ffi::CString::new(bytes).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let free = stat.f_bavail.saturating_mul(stat.f_frsize);
    Some(free / (1024 * 1024))
}

#[cfg(not(unix))]
fn free_disk_mb_impl(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{OutputFormat, Protocol};
    use crate::runner::orchestrator::OrchestratorConfig;
    use std::sync::atomic::{AtomicI64, Ordering};

    /// Clock with a fixed offset from UTC and a manually advanced time.
    /// `offset_minutes = 0` makes local time equal to UTC, which keeps most
    /// assertions trivial; non-zero offsets exercise the local-time maths.
    struct ManualClock {
        now: AtomicI64,
        offset_minutes: i64,
    }

    impl ManualClock {
        fn new(now: i64, offset_minutes: i64) -> Self {
            Self {
                now: AtomicI64::new(now),
                offset_minutes,
            }
        }

        fn set(&self, millis: i64) {
            self.now.store(millis, Ordering::SeqCst);
        }

        fn advance(&self, delta: i64) {
            self.now.fetch_add(delta, Ordering::SeqCst);
        }
    }

    impl Clock for ManualClock {
        fn now_millis(&self) -> i64 {
            self.now.load(Ordering::SeqCst)
        }

        fn local_time(&self, millis: i64) -> (i64, u32) {
            let local = millis + self.offset_minutes * MILLIS_PER_MINUTE;
            let days = local.div_euclid(MILLIS_PER_DAY);
            let minute = (local.rem_euclid(MILLIS_PER_DAY) / MILLIS_PER_MINUTE) as u32;
            // Only monotonicity and equality matter for the day number, so
            // epoch-relative numbering is as good as the CE one chrono uses.
            (days, minute)
        }

        fn local_day_start_millis(&self, millis: i64) -> i64 {
            let local = millis + self.offset_minutes * MILLIS_PER_MINUTE;
            let start_local = local - local.rem_euclid(MILLIS_PER_DAY);
            start_local - self.offset_minutes * MILLIS_PER_MINUTE
        }
    }

    /// 2027-01-04 00:00:00 UTC — an arbitrary but fixed point in time,
    /// chosen to be exactly midnight so local-day maths is easy to follow.
    const T0: i64 = 1_799_020_800_000;

    fn test_clock() -> Arc<ManualClock> {
        Arc::new(ManualClock::new(T0, 0))
    }

    fn scheduler_config(clock: Arc<ManualClock>) -> SchedulerConfig {
        SchedulerConfig {
            tick_interval: Duration::from_millis(10),
            auto_cooldown: Duration::from_secs(24 * 60 * 60),
            clock,
        }
    }

    fn test_env(slug: &str, allow_inference: bool) -> Environment {
        Environment {
            id: 0,
            slug: slug.to_string(),
            name: format!("Env {slug}"),
            router_url: "https://router.example".to_string(),
            admin_email: "".to_string(),
            default_base_url: "https://api.example".to_string(),
            default_api_key: "env-key".to_string(),
            read_token: String::new(),
            allow_inference,
            public: true,
            public_title: String::new(),
            public_title_en: String::new(),
            revision: 0,
            notes: String::new(),
            sort_order: 0,
        }
    }

    fn test_agent(key: &str, version_checked_at: Option<i64>) -> Agent {
        Agent {
            id: 0,
            key: key.to_string(),
            name: format!("Agent {key}"),
            client_family: key.to_string(),
            router_agent_key: key.to_string(),
            protocol: Protocol::Chat,
            preset_key: None,
            binary_path: "/nonexistent/agent".to_string(),
            version_args: "--version".to_string(),
            args_template: "run {{prompt}}".to_string(),
            continue_template: String::new(),
            env_template: String::new(),
            files_template: String::new(),
            output_format: OutputFormat::GenericJson,
            timeout_secs: 30,
            use_tap: false,
            enabled: true,
            public: true,
            sort_order: 0,
            notes: String::new(),
            last_version: "1.0.0".to_string(),
            last_binary_sha256: "sha".to_string(),
            version_checked_at,
        }
    }

    fn test_provider(key: &str) -> Provider {
        Provider {
            id: 0,
            key: key.to_string(),
            name: format!("Provider {key}"),
            name_en: String::new(),
            provider_type: format!("{key}_oauth"),
            family_id: format!("family.{key}_oauth"),
            icon: String::new(),
            enabled: true,
            public: true,
            sort_order: 0,
            notes: String::new(),
        }
    }

    fn test_target(provider_id: i64, environment_id: i64) -> Target {
        Target {
            id: 0,
            provider_id,
            environment_id,
            base_url: "https://share.example".to_string(),
            api_key: "target-key".to_string(),
            share_id: String::new(),
            protocols: vec![Protocol::Chat],
            model_messages: String::new(),
            model_responses: String::new(),
            model_chat: "chat-model".to_string(),
            model_generate_content: String::new(),
            min_interval_secs: 15,
            last_check_status: String::new(),
            last_check_at: None,
            notes: String::new(),
            updated_at: 0,
        }
    }

    struct Fixture {
        db: Arc<Db>,
        clock: Arc<ManualClock>,
        orchestrator: Arc<Orchestrator>,
        scheduler: Arc<Scheduler>,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
        temp: tempfile::TempDir,
    }

    impl Fixture {
        /// One inference-enabled environment, one enabled agent whose version
        /// was just checked (so version detection stays out of the way), one
        /// enabled provider, and a fully configured target serving the agent's
        /// protocol — a runnable cell with no results yet. Settings rows are
        /// absent, so the §5 defaults apply (`schedule` off, budget 400…).
        fn new() -> Self {
            Self::with_allow_inference(true)
        }

        fn with_allow_inference(allow_inference: bool) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let data_dir = temp.path().join("data");
            std::fs::create_dir_all(&data_dir).unwrap();
            let clock = test_clock();
            let now = clock.now_millis();
            let db = Arc::new(Db::open_memory().unwrap());
            let (environment_id, agent_id, provider_id) = db
                .with(|conn| {
                    let environment_id =
                        store::insert_environment(conn, &test_env("test", allow_inference), now)?;
                    let agent_id =
                        store::insert_agent(conn, &test_agent("agent-a", Some(now)), now)?;
                    // The provider key matches the agent's client family, so
                    // the pair is native (`agent-a` × `agent-a_oauth`) and is
                    // enrolled in automatic scheduling by default — no
                    // cell_controls row needed.
                    let provider_id = store::insert_provider(conn, &test_provider("agent-a"), now)?;
                    store::insert_target(conn, &test_target(provider_id, environment_id), now)?;
                    // Free disk is effectively unbounded for tests unless one
                    // deliberately exercises the disk guardrail.
                    store::set_setting(conn, "min_free_disk_mb", "0")?;
                    store::set_setting(conn, "paused", "false")?;
                    Ok::<_, anyhow::Error>((environment_id, agent_id, provider_id))
                })
                .unwrap();
            let orchestrator = Arc::new(Orchestrator::new(
                Arc::clone(&db),
                data_dir,
                OrchestratorConfig::default(),
            ));
            let scheduler = Arc::new(Scheduler::new(
                Arc::clone(&db),
                Arc::clone(&orchestrator),
                scheduler_config(Arc::clone(&clock)),
            ));
            Self {
                db,
                clock,
                orchestrator,
                scheduler,
                environment_id,
                agent_id,
                provider_id,
                temp,
            }
        }

        /// Insert a finished result row for the fixture cell inside its own
        /// run. `created_at` is the row creation time; rows are written with a
        /// caller-chosen status and agent version so freshness is fully
        /// controlled by the test.
        fn insert_result(&self, created_at: i64, status: &str, agent_version: &str) {
            let environment_id = self.environment_id;
            let agent_id = self.agent_id;
            let provider_id = self.provider_id;
            let status = status.to_string();
            let agent_version = agent_version.to_string();
            self.db
                .with(move |conn| {
                    conn.execute(
                        "INSERT INTO runs (environment_id, scope, scenarios, trigger, status, total, completed, router_version, note, created_at, started_at, finished_at)
                         VALUES (?1, 'all', 'basic', 'manual', 'done', 1, 1, '', '', ?2, ?2, ?2)",
                        params![environment_id, created_at],
                    )?;
                    let run_id = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO cell_results (
                           run_id, environment_id, agent_id, provider_id, status, summary,
                           agent_version, binary_sha256, protocol, model, base_host, share_id,
                           router_version, started_at, finished_at, created_at
                         ) VALUES (?1,?2,?3,?4,?5,'',?6,'sha','chat','m','host','','',?7,?7,?7)",
                        params![
                            run_id,
                            environment_id,
                            agent_id,
                            provider_id,
                            status,
                            agent_version,
                            created_at
                        ],
                    )?;
                    Ok(())
                })
                .unwrap();
        }

        fn key(&self) -> CellKey {
            (self.environment_id, self.agent_id, self.provider_id)
        }

        fn pending_contains(&self) -> bool {
            self.scheduler.pending_contains(&self.key())
        }

        fn audit_details(&self) -> Vec<(String, String)> {
            self.db
                .with(|conn| {
                    let mut stmt =
                        conn.prepare("SELECT action, detail FROM audit_log ORDER BY id")?;
                    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
                    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
                })
                .unwrap()
        }
    }

    // ---------- pure time/interval computation ----------

    #[test]
    fn parses_daily_schedule() {
        assert_eq!(parse_daily_schedule("daily@03:00"), Some((3, 0)));
        assert_eq!(parse_daily_schedule("daily@3:30"), Some((3, 30)));
        assert_eq!(parse_daily_schedule("daily@23:59"), Some((23, 59)));
        assert_eq!(parse_daily_schedule("daily@00:00"), Some((0, 0)));
        assert_eq!(parse_daily_schedule("off"), None);
        assert_eq!(parse_daily_schedule(""), None);
        assert_eq!(parse_daily_schedule("daily@24:00"), None);
        assert_eq!(parse_daily_schedule("daily@12:60"), None);
        assert_eq!(parse_daily_schedule("daily@12"), None);
        assert_eq!(parse_daily_schedule("daily@12:5"), None);
        assert_eq!(parse_daily_schedule("daily@12:5x"), None);
        assert_eq!(parse_daily_schedule("hourly@12:00"), None);
        assert_eq!(parse_daily_schedule("daily@1a:00"), None);
    }

    #[test]
    fn diagonal_order_interleaves_agents_and_providers() {
        let positions = diagonal_positions(3, 3);
        assert_eq!(
            positions,
            vec![
                (0, 0),
                (0, 1),
                (1, 0),
                (0, 2),
                (1, 1),
                (2, 0),
                (1, 2),
                (2, 1),
                (2, 2),
            ]
        );
        // Rectangular grids enumerate every position exactly once.
        let positions = diagonal_positions(2, 4);
        assert_eq!(positions.len(), 8);
        let unique: HashSet<_> = positions.iter().collect();
        assert_eq!(unique.len(), 8);
        // Degenerate grids produce nothing rather than panicking.
        assert!(diagonal_positions(0, 3).is_empty());
        assert!(diagonal_positions(3, 0).is_empty());
    }

    #[test]
    fn invocation_estimate_counts_multi_turn_double_and_retries() {
        let all = Scenario::ALL.to_vec();
        // (1 + 1 + 2) × (1 + 1 retry) = 8 with the §5 defaults.
        assert_eq!(estimate_cell_invocations(&all, 1), 8);
        assert_eq!(estimate_cell_invocations(&all, 0), 4);
        assert_eq!(estimate_cell_invocations(&[Scenario::Basic], 2), 3);
        assert_eq!(estimate_cell_invocations(&[Scenario::MultiTurn], 0), 2);
    }

    #[test]
    fn local_time_math_uses_machine_local_day() {
        // T0 is exactly midnight UTC, so with offset 0 local time is UTC.
        let utc = ManualClock::new(T0, 0);
        let (day, minute) = utc.local_time(T0);
        assert_eq!(minute, 0);
        // One millisecond before midnight belongs to the previous local day.
        let (previous_day, _) = utc.local_time(T0 - 1);
        assert_eq!(previous_day, day - 1);
        assert_eq!(utc.local_day_start_millis(T0), T0);
        assert_eq!(utc.local_day_start_millis(T0 + 1234), T0);
        assert_eq!(
            utc.local_time(T0 + (3 * 60 + 42) * MILLIS_PER_MINUTE).1,
            3 * 60 + 42
        );
        // A positive offset shifts only the wall clock: at UTC+8 the same
        // epoch instant is 08:00 local, and local midnight happened eight
        // hours before T0.
        let east = ManualClock::new(T0, 480);
        assert_eq!(east.local_time(T0).1, 8 * 60);
        assert_eq!(east.local_time(T0).0, day);
        assert_eq!(east.local_day_start_millis(T0), T0 - 8 * 3_600_000);
        // A negative offset puts the same instant at 19:00 of the previous
        // local day, whose midnight began nineteen hours before T0.
        let west = ManualClock::new(T0, -300);
        let (west_day, west_minute) = west.local_time(T0);
        assert_eq!(west_minute, 19 * 60);
        assert_eq!(west_day, day - 1);
        assert_eq!(west.local_day_start_millis(T0), T0 - 19 * 3_600_000);
    }

    // ---------- tick behavior over the real enqueue interface ----------

    #[tokio::test]
    async fn never_run_cell_is_enqueued_as_stale() {
        let fixture = Fixture::new();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 1);
        assert_eq!(fixture.orchestrator.queue_len().unwrap(), 1);
        assert!(fixture.pending_contains());
        let audits = fixture.audit_details();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].0, "schedule_batch");
        assert!(audits[0].1.contains("\"kind\":\"stale\""));
        assert!(audits[0].1.contains("\"cells\":1"));
    }

    #[tokio::test]
    async fn fresh_result_is_not_due() {
        let fixture = Fixture::new();
        // Result from one hour ago with matching agent version: fresh.
        fixture.insert_result(fixture.clock.now_millis() - 3_600_000, "pass", "1.0.0");
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        assert_eq!(fixture.orchestrator.queue_len().unwrap(), 0);
    }

    #[tokio::test]
    async fn aged_result_becomes_due_after_stale_after_days() {
        let fixture = Fixture::new();
        let now = fixture.clock.now_millis();
        // 59 days old: not yet stale (strict age, per matrix::is_stale_result).
        fixture.insert_result(now - 59 * MILLIS_PER_DAY, "pass", "1.0.0");
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        // 61 days old: stale. The cooldown (24 h) expired long ago as well.
        fixture.clock.set(now + 2 * MILLIS_PER_DAY);
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 1);
    }

    #[tokio::test]
    async fn disabled_version_trigger_survives_cooldown() {
        let fixture = Fixture::new();
        fixture.insert_result(
            fixture.clock.now_millis() - MILLIS_PER_DAY - 1,
            "pass",
            "0.9.0",
        );
        assert_eq!(fixture.scheduler.tick().await.unwrap().enqueued, 0);
    }

    #[tokio::test]
    async fn version_mismatch_makes_result_stale_and_due() {
        let fixture = Fixture::new();
        fixture
            .db
            .with(|c| store::set_setting(c, "auto_run_on_version_change", "1"))
            .unwrap();
        let now = fixture.clock.now_millis();
        // Fresh by age, but recorded with an agent version that no longer
        // matches — exactly the §3.3/§6.10 expiry semantics. Created more
        // than 24 h ago so the cooldown does not mask the staleness check.
        fixture.insert_result(now - MILLIS_PER_DAY - 1, "pass", "0.9.0");
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 1);
    }

    #[tokio::test]
    async fn active_result_blocks_scheduling() {
        let fixture = Fixture::new();
        let now = fixture.clock.now_millis();
        // A running row is never re-enqueued, even when ancient and mismatched.
        fixture.insert_result(now - 90 * MILLIS_PER_DAY, "running", "0.0.1");
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        // Queued rows get the same avoidance.
        fixture
            .db
            .with(|conn| {
                conn.execute("UPDATE cell_results SET status = 'queued'", [])?;
                Ok(())
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
    }

    #[tokio::test]
    async fn cooldown_suppresses_immediate_refire_and_expires() {
        let fixture = Fixture::new();
        fixture
            .db
            .with(|c| store::set_setting(c, "auto_run_on_version_change", "1"))
            .unwrap();
        let now = fixture.clock.now_millis();
        // Pathological case: the newest row is 12 h old and stale by version
        // mismatch. Without the cooldown every tick would re-enqueue it; the
        // 24 h frequency guardrail suppresses it…
        fixture.insert_result(now - 12 * 3_600_000, "error", "0.9.0");
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        // …and lets it fire once the window has passed.
        fixture.clock.advance(13 * 3_600_000);
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 1);
    }

    #[tokio::test]
    async fn paused_switch_blocks_the_whole_tick_and_hot_reload_picks_up_changes() {
        let fixture = Fixture::new();
        fixture
            .db
            .with(|conn| store::set_setting(conn, "paused", "1"))
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert!(report.paused);
        assert_eq!(report.enqueued, 0);
        assert_eq!(fixture.orchestrator.queue_len().unwrap(), 0);

        // The setting is re-read every cycle: unpausing enables scheduling
        // with no restart and no other intervention (hot config).
        fixture
            .db
            .with(|conn| store::set_setting(conn, "paused", "0"))
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert!(!report.paused);
        assert_eq!(report.enqueued, 1);
    }

    #[tokio::test]
    async fn read_only_environment_is_never_scheduled() {
        let fixture = Fixture::with_allow_inference(false);
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        assert_eq!(fixture.orchestrator.queue_len().unwrap(), 0);
    }

    #[tokio::test]
    async fn daily_schedule_fires_once_per_local_day() {
        let fixture = Fixture::new();
        let start = fixture.clock.now_millis(); // T0 = local midnight, offset 0
        fixture
            .db
            .with(|conn| store::set_setting(conn, "schedule", "daily@03:00"))
            .unwrap();
        // The cell carries a fresh result from 26 h ago, so the stale scan
        // stays out of the way of the fire/no-fire assertions below.
        fixture.insert_result(start - 26 * 3_600_000, "pass", "1.0.0");

        // 02:59 — too early.
        fixture.clock.set(start + (2 * 60 + 59) * MILLIS_PER_MINUTE);
        let report = fixture.scheduler.tick().await.unwrap();
        assert!(!report.daily_fired);
        assert_eq!(report.enqueued, 0);
        // 03:00 — fires: the cell's only row is older than the 24 h cooldown,
        // so it participates in the sweep with the schedule trigger.
        fixture.clock.set(start + 3 * 60 * MILLIS_PER_MINUTE);
        let report = fixture.scheduler.tick().await.unwrap();
        assert!(report.daily_fired);
        assert_eq!(report.enqueued, 1);
        assert!(fixture
            .audit_details()
            .iter()
            .any(|(action, detail)| action == "schedule_batch"
                && detail.contains("\"kind\":\"schedule\"")));
        let queue_after_fire = fixture.orchestrator.queue_len().unwrap();
        assert_eq!(queue_after_fire, 1);
        // 04:00 same day — must not fire again even though the cell is still
        // sitting in the queue (no worker drained it in this test). The
        // pending memory alone suppresses both fire and scan.
        fixture.clock.set(start + 4 * 60 * MILLIS_PER_MINUTE);
        let report = fixture.scheduler.tick().await.unwrap();
        assert!(!report.daily_fired);
        assert_eq!(report.enqueued, 0);
        assert_eq!(fixture.orchestrator.queue_len().unwrap(), queue_after_fire);
        // Next day 02:59 — still nothing.
        fixture
            .clock
            .set(start + MILLIS_PER_DAY + (2 * 60 + 59) * MILLIS_PER_MINUTE);
        let report = fixture.scheduler.tick().await.unwrap();
        assert!(!report.daily_fired);
        // Next day 03:00 — the persisted fire date is what matters now: a
        // brand-new scheduler AND a brand-new orchestrator (empty in-memory
        // queue, i.e. a simulated restart after the first sweep drained) fire
        // exactly one new batch for the same database.
        let data_dir2 = fixture.temp.path().join("data2");
        std::fs::create_dir_all(&data_dir2).unwrap();
        let orchestrator2 = Arc::new(Orchestrator::new(
            Arc::clone(&fixture.db),
            data_dir2,
            OrchestratorConfig::default(),
        ));
        let clock2 = Arc::clone(&fixture.clock);
        clock2.set(start + MILLIS_PER_DAY + 3 * 60 * MILLIS_PER_MINUTE);
        let scheduler2 = Scheduler::new(
            Arc::clone(&fixture.db),
            orchestrator2,
            scheduler_config(clock2),
        );
        let report = scheduler2.tick().await.unwrap();
        assert!(report.daily_fired);
        assert_eq!(report.enqueued, 1);
    }

    #[tokio::test]
    async fn schedule_off_means_no_daily_fire_but_stale_scan_still_arms() {
        let fixture = Fixture::new();
        // Default settings: schedule is `off`. The never-run cell is still
        // picked up — continuous revalidation is the sustainability mechanism,
        // while `schedule` only controls the fixed-time full sweep.
        let report = fixture.scheduler.tick().await.unwrap();
        assert!(!report.daily_fired);
        assert_eq!(report.enqueued, 1);
    }

    #[tokio::test]
    async fn queued_cells_are_not_double_enqueued_across_ticks() {
        let fixture = Fixture::new();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 1);
        // The cell waits in the queue (no worker drains it in this test); the
        // next ticks must not pile up duplicates.
        for _ in 0..3 {
            let report = fixture.scheduler.tick().await.unwrap();
            assert_eq!(report.enqueued, 0);
        }
        assert_eq!(fixture.orchestrator.queue_len().unwrap(), 1);
    }

    #[tokio::test]
    async fn budget_exhaustion_blocks_automatic_enqueueing() {
        let fixture = Fixture::new();
        let now = fixture.clock.now_millis();
        // Tiny budget: one all-scenarios cell already costs 8 worst-case
        // invocations under the §5 retry default.
        fixture
            .db
            .with(|conn| store::set_setting(conn, "daily_invocation_budget", "4"))
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        assert!(report.budget_blocked > 0);

        // Spend history counts too. The rows worth 4 invocations (multi_turn
        // counts double per §6.2) belong to a *second* cell: written on the
        // fixture cell itself they would be a fresh result suppressing its
        // due-ness for a cooldown day, which is not what is under test here.
        let environment_id = fixture.environment_id;
        let agent_id = fixture.agent_id;
        let provider_b = fixture
            .db
            .with(move |conn| {
                let provider_b = store::insert_provider(conn, &test_provider("prov-b"), now)?;
                store::insert_target(conn, &test_target(provider_b, environment_id), now)?;
                Ok::<_, anyhow::Error>(provider_b)
            })
            .unwrap();
        fixture
            .db
            .with(move |conn| {
                conn.execute(
                    "INSERT INTO runs (environment_id, scope, scenarios, trigger, status, total, completed, router_version, note, created_at)
                     VALUES (?1, 'all', 'basic', 'manual', 'done', 1, 1, '', '', ?2)",
                    params![environment_id, now],
                )?;
                let run_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO cell_results (run_id, environment_id, agent_id, provider_id, status, created_at)
                     VALUES (?1, ?2, ?3, ?4, 'pass', ?5)",
                    params![run_id, environment_id, agent_id, provider_b, now],
                )?;
                let cell_id = conn.last_insert_rowid();
                for scenario in ["multi_turn", "basic", "tool"] {
                    conn.execute(
                        "INSERT INTO scenario_results (cell_result_id, scenario, status, attempts, created_at)
                         VALUES (?1, ?2, 'pass', 1, ?3)",
                        params![cell_id, scenario, now],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        fixture
            .db
            .with(|conn| store::set_setting(conn, "daily_invocation_budget", "12"))
            .unwrap();
        // 4 invocations used today + worst-case 8 for the cell = exactly the
        // budget: allowed (the guard is strict inequality on the excess).
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 1);
        assert!(fixture.pending_contains());
    }

    #[tokio::test]
    async fn budget_usage_resets_with_the_local_day() {
        let fixture = Fixture::new();
        let now = fixture.clock.now_millis();
        // Yesterday's invocations must not count against today: fill the past
        // with rows dated 25 h ago and confirm the scan still fires.
        let environment_id = fixture.environment_id;
        let agent_id = fixture.agent_id;
        let provider_id = fixture.provider_id;
        fixture
            .db
            .with(move |conn| {
                conn.execute(
                    "INSERT INTO runs (environment_id, scope, scenarios, trigger, status, total, completed, router_version, note, created_at)
                     VALUES (?1, 'all', 'basic', 'manual', 'done', 1, 1, '', '', ?2)",
                    params![environment_id, now - 25 * 3_600_000],
                )?;
                let run_id = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO cell_results (run_id, environment_id, agent_id, provider_id, status, created_at)
                     VALUES (?1, ?2, ?3, ?4, 'pass', ?5)",
                    params![run_id, environment_id, agent_id, provider_id, now - 25 * 3_600_000],
                )?;
                let cell_id = conn.last_insert_rowid();
                for _ in 0..50 {
                    conn.execute(
                        "INSERT INTO scenario_results (cell_result_id, scenario, status, attempts, created_at)
                         VALUES (?1, 'multi_turn', 'pass', 9, ?2)",
                        params![cell_id, now - 25 * 3_600_000],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        // The cell's fresh-looking latest result is 25 h old with a matching
        // version — hmm, it is fresh, so make it stale by aging the clock
        // instead: jump 61 days ahead. The ancient spend rows still must not
        // count, so the scan fires.
        fixture.clock.advance(61 * MILLIS_PER_DAY);
        fixture
            .db
            .with(|conn| store::set_setting(conn, "daily_invocation_budget", "9"))
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 1);
    }

    #[tokio::test]
    async fn disk_guardrail_blocks_when_free_space_is_low() {
        let fixture = Fixture::new();
        // Asking for more free disk than any machine has exercises the same
        // comparison as a genuinely full disk.
        fixture
            .db
            .with(|conn| store::set_setting(conn, "min_free_disk_mb", "999999999999"))
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert!(report.disk_blocked);
        assert_eq!(report.enqueued, 0);
    }

    #[tokio::test]
    async fn non_runnable_cells_are_never_due() {
        let fixture = Fixture::new();
        // Remove the model for the agent's protocol: the cell becomes
        // not-applicable per §3.2, whatever its freshness.
        fixture
            .db
            .with(|conn| {
                conn.execute("UPDATE targets SET model_chat = ''", [])?;
                Ok(())
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        // Same for a missing target entirely.
        fixture
            .db
            .with(|conn| {
                conn.execute("DELETE FROM targets", [])?;
                Ok(())
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
    }

    #[tokio::test]
    async fn disabled_agent_or_provider_is_skipped() {
        let fixture = Fixture::new();
        fixture
            .db
            .with(|conn| {
                conn.execute("UPDATE agents SET enabled = 0", [])?;
                Ok(())
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        fixture
            .db
            .with(|conn| {
                conn.execute("UPDATE agents SET enabled = 1", [])?;
                conn.execute("UPDATE providers SET enabled = 0", [])?;
                Ok(())
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
    }

    #[tokio::test]
    async fn run_loop_exits_on_cancellation() {
        let fixture = Fixture::new();
        let cancel = CancellationToken::new();
        cancel.cancel();
        // Pre-cancelled token: the loop returns immediately without ticking.
        fixture.scheduler.run(cancel.clone()).await.unwrap();
        assert_eq!(fixture.orchestrator.queue_len().unwrap(), 0);

        // A live loop exits promptly after cancellation rather than hanging.
        let cancel = CancellationToken::new();
        let scheduler = Arc::clone(&fixture.scheduler);
        let token = cancel.clone();
        let mut handle = tokio::spawn(async move { scheduler.run(token).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        match tokio::time::timeout(Duration::from_secs(2), &mut handle).await {
            Ok(joined) => {
                joined.expect("scheduler task panicked").unwrap();
            }
            Err(_) => {
                // Abort before panicking: an orphaned never-ending task would
                // otherwise keep the test runtime alive at drop and turn a
                // failure into a suite-wide hang.
                handle.abort();
                panic!("scheduler loop did not exit after cancellation");
            }
        }
    }

    // ---------- version check ----------

    #[cfg(unix)]
    fn write_versioned_fake_cli(path: &Path, version: &str) {
        use std::os::unix::fs::PermissionsExt;
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then printf '%s\\n' 'fake {version}'; exit 0; fi\nexit 1\n"
        );
        std::fs::write(path, script).unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_check_detects_change_and_fires_row_revalidation() {
        let fixture = Fixture::new();
        let script = fixture.temp.path().join("fake-agent");
        write_versioned_fake_cli(&script, "1.0.0");
        let script_text = script.to_string_lossy().into_owned();
        fixture
            .db
            .with(move |conn| {
                // Never checked before (NULL) → due at the first tick.
                conn.execute(
                    "UPDATE agents SET binary_path = ?1, version_checked_at = NULL",
                    params![script_text],
                )?;
                store::set_setting(conn, "auto_run_on_version_change", "1")?;
                // The stored fingerprint differs from what the binary reports.
                conn.execute(
                    "UPDATE agents SET last_version = '0.9.0', last_binary_sha256 = 'old'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        // Give the cell a recent result recorded on the OLD version: fresh by
        // age, so only the version edge can be responsible for any enqueueing.
        let now = fixture.clock.now_millis();
        fixture.insert_result(now - 3_600_000, "pass", "0.9.0");

        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.version_checked, 1);
        assert_eq!(report.version_changed, 1);
        assert_eq!(report.enqueued, 1, "version-change revalidation of the row");
        let audits = fixture.audit_details();
        assert!(audits
            .iter()
            .any(|(action, detail)| action == "schedule_batch"
                && detail.contains("\"kind\":\"version_change\"")));
        // The fingerprint is persisted and the sighting recorded (§6.10).
        let agent_id = fixture.agent_id;
        fixture
            .db
            .with(move |conn| {
                let (version, checked): (String, Option<i64>) = conn.query_row(
                    "SELECT last_version, version_checked_at FROM agents WHERE id = ?1",
                    [agent_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(version, "1.0.0");
                assert!(checked.is_some());
                let sightings: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM agent_versions WHERE agent_id = ?1 AND version = '1.0.0'",
                    [agent_id],
                    |row| row.get(0),
                )?;
                assert_eq!(sightings, 1);
                Ok(())
            })
            .unwrap();

        // Same version again on the next check: no new edge, no new enqueue.
        fixture.clock.advance(61 * MILLIS_PER_MINUTE);
        fixture
            .db
            .with(|conn| {
                conn.execute("UPDATE agents SET version_checked_at = NULL", [])?;
                Ok(())
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.version_checked, 1);
        assert_eq!(report.version_changed, 0);
        assert_eq!(report.enqueued, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_change_without_auto_run_does_not_enqueue() {
        let fixture = Fixture::new();
        let script = fixture.temp.path().join("fake-agent");
        write_versioned_fake_cli(&script, "2.0.0");
        let script_text = script.to_string_lossy().into_owned();
        fixture
            .db
            .with(move |conn| {
                conn.execute(
                    "UPDATE agents SET binary_path = ?1, version_checked_at = NULL, last_version = '1.5.0'",
                    params![script_text],
                )?;
                Ok(())
            })
            .unwrap();
        // Fresh result so the stale scan stays quiet;
        // `auto_run_on_version_change` keeps its default (off).
        let now = fixture.clock.now_millis();
        fixture.insert_result(now - 3_600_000, "pass", "1.5.0");
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.version_changed, 1);
        assert_eq!(report.enqueued, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_version_detection_is_throttled_by_interval() {
        let fixture = Fixture::new();
        // The fixture binary path does not exist; detection must fail, but
        // `version_checked_at` still advances so the probe is per-interval
        // rather than per-tick.
        fixture
            .db
            .with(|conn| {
                conn.execute("UPDATE agents SET version_checked_at = NULL", [])?;
                Ok(())
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.version_checked, 1);
        let agent_id = fixture.agent_id;
        let expected = fixture.clock.now_millis();
        let checked: Option<i64> = fixture
            .db
            .with(move |conn| {
                Ok(conn.query_row(
                    "SELECT version_checked_at FROM agents WHERE id = ?1",
                    [agent_id],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(checked, Some(expected));
    }

    #[tokio::test]
    async fn non_native_cells_are_never_auto_scheduled() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let clock = test_clock();
        let now = clock.now_millis();
        let db = Arc::new(Db::open_memory().unwrap());
        db.with(|conn| {
            let environment_id = store::insert_environment(conn, &test_env("manual", true), now)?;
            // `agent-a` × `prov-a_oauth` is a cross-product pair: the stem
            // `prov-a` matches neither the family `agent-a` exactly nor at a
            // hyphen boundary.
            let agent_id = store::insert_agent(conn, &test_agent("agent-a", Some(now)), now)?;
            let provider_id = store::insert_provider(conn, &test_provider("prov-a"), now)?;
            store::insert_target(conn, &test_target(provider_id, environment_id), now)?;
            store::set_setting(conn, "min_free_disk_mb", "0")?;
            store::set_setting(conn, "paused", "false")?;
            // Even a leftover explicit opt-in row cannot arm a non-native
            // cell: the native-pair restriction is hard, not a default.
            store::set_cell_auto_enabled(conn, environment_id, agent_id, provider_id, true, now)?;
            Ok(())
        })
        .unwrap();
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&db),
            data_dir,
            OrchestratorConfig::default(),
        ));
        let scheduler = Scheduler::new(db, orchestrator, scheduler_config(clock));
        let report = scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);
        drop(temp);
    }

    #[tokio::test]
    async fn native_pair_opt_out_blocks_and_reenable_restores_scheduling() {
        let fixture = Fixture::new();
        let now = fixture.clock.now_millis();
        // The operator opts the native cell out before the first tick. The
        // never-run cell would otherwise be due immediately, so nothing
        // enqueued can only be the opt-out at work.
        fixture
            .db
            .with(move |conn| {
                store::set_cell_auto_enabled(
                    conn,
                    fixture.environment_id,
                    fixture.agent_id,
                    fixture.provider_id,
                    false,
                    now,
                )
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 0);

        // Re-enabling restores the default behavior.
        fixture
            .db
            .with(move |conn| {
                store::set_cell_auto_enabled(
                    conn,
                    fixture.environment_id,
                    fixture.agent_id,
                    fixture.provider_id,
                    true,
                    now,
                )
            })
            .unwrap();
        let report = fixture.scheduler.tick().await.unwrap();
        assert_eq!(report.enqueued, 1);
    }

    // ---------- ordering across a matrix ----------

    #[tokio::test]
    async fn batch_enqueues_multiple_due_cells_in_one_audit_row_per_env() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let clock = test_clock();
        let now = clock.now_millis();
        let db = Arc::new(Db::open_memory().unwrap());
        db.with(|conn| {
            let environment_id = store::insert_environment(conn, &test_env("multi", true), now)?;
            // Matching names: agent `alpha` × provider `alpha_oauth` and
            // `beta` × `beta_oauth` are the two native pairs of this 2×2
            // matrix; the cross combinations are never auto-scheduled.
            for (idx, key) in ["alpha", "beta"].iter().enumerate() {
                let mut agent = test_agent(key, Some(now));
                agent.sort_order = idx as i64;
                store::insert_agent(conn, &agent, now)?;
                let mut provider = test_provider(key);
                provider.sort_order = idx as i64;
                store::insert_provider(conn, &provider, now)?;
            }
            for key in ["alpha", "beta"] {
                let provider_id: i64 =
                    conn.query_row("SELECT id FROM providers WHERE key = ?1", [key], |row| {
                        row.get(0)
                    })?;
                store::insert_target(conn, &test_target(provider_id, environment_id), now)?;
            }
            store::set_setting(conn, "min_free_disk_mb", "0")?;
            store::set_setting(conn, "paused", "false")?;
            Ok(())
        })
        .unwrap();
        let orchestrator = Arc::new(Orchestrator::new(
            Arc::clone(&db),
            data_dir,
            OrchestratorConfig::default(),
        ));
        let scheduler = Arc::new(Scheduler::new(
            Arc::clone(&db),
            Arc::clone(&orchestrator),
            scheduler_config(clock),
        ));

        let report = scheduler.tick().await.unwrap();
        // All four cells are runnable and never ran, but only the two native
        // diagonal pairs are eligible for automatic scheduling.
        assert_eq!(report.enqueued, 2);
        assert_eq!(orchestrator.queue_len().unwrap(), 2);
        let audits = db
            .with(|conn| {
                let mut stmt =
                    conn.prepare("SELECT detail FROM audit_log WHERE action = 'schedule_batch'")?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        assert_eq!(audits.len(), 1, "one audit row for the single environment");
        assert!(audits[0].contains("\"cells\":2"));
        drop(temp);
    }
}
