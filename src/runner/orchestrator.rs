//! Run orchestration for one matrix cell.
//!
//! This module is the M2 closed loop between configuration rows, command
//! templates, the process executor, judging and SQLite persistence. It is
//! deliberately independent from the web layer: manual run actions and future
//! schedulers both use the same in-memory queue and `run_cell` path.
//!
//! Scope notes matching the current M2 codebase:
//!
//! - CLI terminal events determine the original verdict. An optional local
//!   tap records transport evidence. Later Router confirmation can supplement
//!   the administrator's read-only preview without rewriting that verdict.
//! - Reserve at enqueue, debit each started attempt, release unused reservations on exit.

use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{params, Connection};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

use crate::db::Db;
use crate::matrix::{self, CellAvailability, ScenarioOutcome};
use crate::models::{
    Agent, CellStatus, Environment, Machine, RunStatus, Scenario, Settings, StepStatus, Target,
    Trigger,
};
use crate::runner::executor::{
    ArtifactInput, CancellationReceiver, Executor, RunOutcome, ScenarioRun, ScenarioRunRequest,
    Turn2Disposition,
};
use crate::runner::parse::{answer_contains_digits, answer_contains_token};
use crate::runner::redact::{redact_text, safe_command_display};
use crate::runner::template::{render_args, CommandTemplates, RenderedCommand, TemplateContext};
use crate::runner::version::{detect_version, DetectedVersion};
use crate::store;
use crate::util::{self, head_tail_excerpt, truncate_chars};

/// Cooperative cancellation token accepted by the orchestrator.
///
/// `tokio-util` is intentionally not a dependency of this crate, and the
/// executor already speaks `watch::Receiver<bool>`. This small token therefore
/// wraps a watch channel while exposing the familiar clone/cancel shape of a
/// cancellation token. Clones share cancellation state.
#[derive(Clone)]
pub struct CancellationToken {
    sender: Arc<watch::Sender<bool>>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        let (sender, _) = watch::channel(false);
        Self {
            sender: Arc::new(sender),
        }
    }

    pub fn cancel(&self) {
        // `watch::Sender::send` drops the value entirely when no receiver is
        // subscribed at that instant, which would make cancellation depend on
        // a subscriber happening to listen right now. `send_replace` stores
        // unconditionally, so later `is_cancelled`/`borrow` observers and
        // future subscribers still see the cancelled state.
        let _ = self.sender.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }

    pub fn receiver(&self) -> CancellationReceiver {
        self.sender.subscribe()
    }

    /// Wait until cancellation is requested.
    pub async fn cancelled(&self) {
        let mut receiver = self.receiver();
        loop {
            // Check before waiting: a cancellation landing between token
            // creation and this subscribe is already stored in the channel,
            // and a fresh receiver treats the current value as seen, so
            // `changed()` alone could miss it.
            if *receiver.borrow() {
                return;
            }
            if receiver.changed().await.is_err() {
                // The token itself keeps one sender alive, so this is only
                // reachable after unusual external manipulation. Treat it as
                // terminal rather than spinning.
                return;
            }
        }
    }
}

/// Static orchestrator configuration. Values loaded from the `settings` table
/// (notably `paused`) are still read for every run so admin edits apply without
/// rebuilding this object.
#[derive(Clone, Debug)]
pub struct OrchestratorConfig {
    /// Global number of cells executing at once. The constructor clamps this to
    /// the §5/§6.2 range of 1 through 8.
    pub max_concurrent: usize,
    /// Whether the `paused` automatic-scheduling switch also rejects direct manual runs. Normally false: the operator must always be able to start a cell explicitly.
    pub respect_paused: bool,
    /// Trigger recorded for runs started through `run_cell`/`enqueue` when the
    /// job does not carry a more specific trigger.
    pub trigger: Trigger,
    /// Actor IP written to audit rows. Empty means an internal/scheduler actor.
    pub actor_ip: String,
    /// Optional broadcast channel receiving JSON run lifecycle events.
    pub events: Option<tokio::sync::broadcast::Sender<String>>,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            respect_paused: false,
            trigger: Trigger::Manual,
            actor_ip: String::new(),
            events: None,
        }
    }
}

impl From<usize> for OrchestratorConfig {
    fn from(max_concurrent: usize) -> Self {
        Self {
            max_concurrent,
            ..Self::default()
        }
    }
}

/// One queued cell execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellRunRequest {
    pub environment_id: i64,
    pub agent_id: i64,
    pub provider_id: i64,
    pub scenarios: Vec<Scenario>,
    pub trigger: Trigger,
    pub recommended: bool,
    pub(crate) ops_id: Option<String>,
    pub(crate) diagnostic: bool,
    reserved: i64,
    expected_context: Option<String>,
}

impl CellRunRequest {
    pub fn new(
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
        scenarios: Vec<Scenario>,
    ) -> Self {
        Self {
            environment_id,
            agent_id,
            provider_id,
            scenarios,
            trigger: Trigger::Manual,
            recommended: false,
            reserved: 0,
            ops_id: None,
            diagnostic: false,
            expected_context: None,
        }
    }

    pub(crate) fn with_context(mut self, context: String) -> Self {
        self.expected_context = Some(context);
        self
    }
    pub fn with_trigger(mut self, trigger: Trigger) -> Self {
        self.trigger = trigger;
        self
    }
}

/// Public, non-secret outcome of one scenario inside a cell run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScenarioReport {
    pub scenario: Scenario,
    pub status: StepStatus,
    pub reason_code: String,
    pub attempts: i64,
    pub duration_ms: Option<i64>,
    pub expected: String,
    pub artifact_path: String,
}

/// Public report returned after `run_cell` has committed its final database
/// state. `error` is reserved for orchestrator/infrastructure errors; normal
/// incompatibilities are represented by `conclusion` and scenario statuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunReport {
    pub run_id: i64,
    pub cell_result_id: i64,
    pub scenarios: Vec<ScenarioReport>,
    pub conclusion: CellStatus,
    pub summary: String,
    pub error: Option<String>,
}

/// Error returned when a second caller tries to execute a cell that is already
/// active in this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellAlreadyRunning {
    pub environment_id: i64,
    pub agent_id: i64,
    pub provider_id: i64,
}

impl fmt::Display for CellAlreadyRunning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cell is already running: env={} agent={} provider={}",
            self.environment_id, self.agent_id, self.provider_id
        )
    }
}

/// Result of a per-cell stop request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellCancelOutcome {
    /// One or more not-yet-started queue entries were removed.
    QueuedRemoved(usize),
    /// A running cell received cooperative cancellation.
    RunningSignalled,
    /// The cell was neither queued nor running in this process.
    NotFound,
}

type ActiveGuards = (CellGuard, CellTokenGuard);
struct CellTokenGuard {
    key: CellKey,
    tokens: Arc<StdMutex<HashMap<CellKey, CancellationToken>>>,
}

impl Drop for CellTokenGuard {
    fn drop(&mut self) {
        if let Ok(mut tokens) = self.tokens.lock() {
            tokens.remove(&self.key);
        }
    }
}

impl std::error::Error for CellAlreadyRunning {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CellKey {
    environment_id: i64,
    agent_id: i64,
    provider_id: i64,
}

struct CellGuard {
    key: CellKey,
    active: Arc<StdMutex<HashMap<CellKey, i64>>>,
}

impl Drop for CellGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.key);
        }
    }
}

type ShareGates = Arc<StdMutex<HashMap<(i64, String), std::sync::Weak<tokio::sync::Mutex<()>>>>>;

/// Async orchestrator shared by manual runs, the in-memory queue worker and
/// future scheduler code.
#[derive(Clone)]
pub struct Orchestrator {
    pub(crate) maintenance: Arc<std::sync::atomic::AtomicBool>,
    db: Arc<Db>,
    data_dir: PathBuf,
    executor: Executor,
    config: OrchestratorConfig,
    concurrency: Arc<Semaphore>,
    active_cells: Arc<StdMutex<HashMap<CellKey, i64>>>,
    active_tokens: Arc<StdMutex<HashMap<CellKey, CancellationToken>>>,
    queue: Arc<StdMutex<VecDeque<CellRunRequest>>>,
    share_gates: ShareGates,
    tap: Option<crate::runner::tap::Tap>,
}

impl Orchestrator {
    /// Construct an orchestrator. The third argument accepts either a plain
    /// `usize` (global concurrency) or a full [`OrchestratorConfig`].
    pub fn new(
        db: impl Into<Arc<Db>>,
        data_dir: impl Into<PathBuf>,
        config: impl Into<OrchestratorConfig>,
    ) -> Self {
        let data_dir = data_dir.into();
        let mut config = config.into();
        config.max_concurrent = config.max_concurrent.clamp(1, 8);
        Self {
            db: db.into(),
            executor: Executor::new(data_dir.clone()),
            data_dir,
            concurrency: Arc::new(Semaphore::new(config.max_concurrent)),
            config,
            active_cells: Default::default(),
            maintenance: Default::default(),
            active_tokens: Arc::new(StdMutex::new(HashMap::new())),
            queue: Arc::new(StdMutex::new(VecDeque::new())),
            share_gates: Arc::default(),
            tap: None,
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Execute one cell with a fresh, uncancelled token.
    pub async fn run_cell(
        &self,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
        scenarios: Vec<Scenario>,
    ) -> Result<RunReport> {
        self.run_cell_with_cancellation(
            environment_id,
            agent_id,
            provider_id,
            scenarios,
            CancellationToken::new(),
        )
        .await
    }

    /// Execute one cell and propagate cooperative cancellation into every
    /// executor invocation. Cancellation is a validation outcome, not an
    /// orchestrator error: started scenarios become `cancelled` and the run row
    /// is finished as `cancelled`.
    pub async fn run_cell_with_cancellation(
        &self,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
        scenarios: Vec<Scenario>,
        cancellation: CancellationToken,
    ) -> Result<RunReport> {
        let job = CellRunRequest::new(environment_id, agent_id, provider_id, scenarios)
            .with_trigger(self.config.trigger);
        self.run_cell_impl(job, cancellation, None).await
    }

    /// Add a cell to the in-memory FIFO queue. This is intentionally only a
    /// process-local skeleton; no durable scheduling state is implied.
    pub fn enqueue(
        &self,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
        scenarios: Vec<Scenario>,
    ) -> Result<()> {
        self.enqueue_job(
            CellRunRequest::new(environment_id, agent_id, provider_id, scenarios)
                .with_trigger(self.config.trigger),
        )
    }

    /// Add a fully-described job to the queue.
    pub fn enqueue_job(&self, job: CellRunRequest) -> Result<()> {
        use crate::scheduler::Clock;
        self.enqueue_for_day(
            job,
            crate::scheduler::SystemClock.local_day_start_millis(util::now_millis()),
        )
    }
    pub(crate) fn enqueue_for_day(&self, mut job: CellRunRequest, day: i64) -> Result<()> {
        ensure!(
            !job.scenarios.is_empty(),
            "cannot enqueue a cell with no scenarios"
        );
        let mut queue = self
            .queue
            .lock()
            .map_err(|_| anyhow!("orchestrator queue lock poisoned"))?;
        let environment_id = job.environment_id;
        let agent_id = job.agent_id;
        let provider_id = job.provider_id;
        ensure!(
            !self.maintenance.load(std::sync::atomic::Ordering::SeqCst),
            "服务维护中"
        );
        ensure!(queue.len() < 256, "队列已满");
        ensure!(
            !queue
                .iter()
                .any(|j| (j.environment_id, j.agent_id, j.provider_id)
                    == (environment_id, agent_id, provider_id))
                && !self.cell_is_running(environment_id, agent_id, provider_id),
            "此组合正在运行或已排队"
        );
        let context = self.db.with(|c| {
            use crate::scheduler::estimate_cell_invocations;
            let settings = store::load_settings(c)?;
            let used: i64 = c.query_row(
                "SELECT coalesce(sum(units),0) FROM invocation_debits WHERE at>=?1",
                [day],
                |r| r.get(0),
            )?;
            check_share(c, environment_id, provider_id, util::now_millis())?;
            job.reserved = estimate_cell_invocations(&job.scenarios, settings.retry_on_error);
            let active = self
                .active_cells
                .lock()
                .map_err(|_| anyhow!("active cells"))?
                .values()
                .sum::<i64>();
            let reserved = queue
                .iter()
                .chain(std::iter::once(&job))
                .map(|j| estimate_cell_invocations(&j.scenarios, settings.retry_on_error))
                .sum::<i64>();
            ensure!(
                used.saturating_add(active).saturating_add(reserved)
                    <= settings.daily_invocation_budget,
                "今日预算不足，含排队任务及重试预留"
            );
            store::execution_context(c, environment_id, agent_id, provider_id)
        })?;
        ensure!(!context.is_empty(), "目标不存在");
        if let Some(expected) = &job.expected_context {
            ensure!(expected == &context, "测试目标已改变");
        }
        job.expected_context = Some(context);
        let private = job.diagnostic;
        queue.push_back(job);
        drop(queue);
        if !private {
            self.emit_cell_event("run_queued", environment_id, agent_id, provider_id, None);
        }
        Ok(())
    }

    pub(crate) fn remove_ops(&self, id: &str) -> Result<()> {
        let mut q = self.queue.lock().map_err(|_| anyhow!("queue"))?;
        if let Some(index) = q.iter().position(|j| j.ops_id.as_deref() == Some(id)) {
            self.db.with(|c| crate::ops::finish(c, id, "cancelled"))?;
            q.remove(index);
        }
        Ok(())
    }

    pub fn queue_len(&self) -> Result<usize> {
        let queue = self
            .queue
            .lock()
            .map_err(|_| anyhow!("orchestrator queue lock poisoned"))?;
        Ok(queue.len())
    }

    /// Stop one cell: remove it from the pending queue when not started yet,
    /// or signal cooperative cancellation to the running executor. This is
    /// intentionally process-local, matching the queue itself.
    pub fn cancel_cell(
        &self,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
    ) -> Result<CellCancelOutcome> {
        let key = CellKey {
            environment_id,
            agent_id,
            provider_id,
        };
        let removed = {
            let mut queue = self
                .queue
                .lock()
                .map_err(|_| anyhow!("orchestrator queue lock poisoned"))?;
            let before = queue.len();
            if let Some(index) = queue.iter().position(|j| {
                (j.environment_id, j.agent_id, j.provider_id)
                    == (environment_id, agent_id, provider_id)
            }) {
                if let Some(id) = &queue[index].ops_id {
                    self.db.with(|c| crate::ops::finish(c, id, "cancelled"))?;
                }
                queue.remove(index);
            }
            before - queue.len()
        };
        if removed > 0 {
            return Ok(CellCancelOutcome::QueuedRemoved(removed));
        }
        let token = self
            .active_tokens
            .lock()
            .map_err(|_| anyhow!("active-token lock poisoned"))?
            .get(&key)
            .cloned();
        if let Some(token) = token {
            token.cancel();
            return Ok(CellCancelOutcome::RunningSignalled);
        }
        Ok(CellCancelOutcome::NotFound)
    }

    pub fn busy(&self) -> bool {
        self.queue_len().unwrap_or(1) != 0
            || self.active_cells.lock().map_or(true, |a| !a.is_empty())
    }

    pub fn cell_is_active_or_queued(
        &self,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
    ) -> bool {
        let key = CellKey {
            environment_id,
            agent_id,
            provider_id,
        };
        let active = self
            .active_cells
            .lock()
            .map(|cells| cells.contains_key(&key))
            .unwrap_or(false);
        active
            || self
                .queue
                .lock()
                .map(|queue| {
                    queue.iter().any(|job| {
                        job.environment_id == environment_id
                            && job.agent_id == agent_id
                            && job.provider_id == provider_id
                    })
                })
                .unwrap_or(false)
    }

    /// Whether the cell has a worker actively executing it right now.
    pub fn cell_is_running(&self, environment_id: i64, agent_id: i64, provider_id: i64) -> bool {
        let key = CellKey {
            environment_id,
            agent_id,
            provider_id,
        };
        self.active_cells
            .lock()
            .map(|cells| cells.contains_key(&key))
            .unwrap_or(false)
    }

    /// Whether the cell is still waiting in the in-memory FIFO queue.
    pub fn cell_is_queued(&self, environment_id: i64, agent_id: i64, provider_id: i64) -> bool {
        self.queue
            .lock()
            .map(|queue| {
                queue.iter().any(|job| {
                    job.environment_id == environment_id
                        && job.agent_id == agent_id
                        && job.provider_id == provider_id
                })
            })
            .unwrap_or(false)
    }

    /// Pop and execute one queued cell. Returns `Ok(None)` when the queue is
    /// empty. A conflicting cell is put back at the end before the conflict
    /// error is returned, so a worker does not silently drop queued work.
    pub async fn run_next(&self) -> Result<Option<RunReport>> {
        self.run_next_with_cancellation(CancellationToken::new())
            .await
    }

    /// Cancellation-aware variant of [`Orchestrator::run_next`].
    pub async fn run_next_with_cancellation(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Option<RunReport>> {
        let Some((job, guards)) = self.pop_queue(&cancellation)? else {
            return Ok(None);
        };
        self.run_cell_impl(job, cancellation, Some(guards))
            .await
            .map(Some)
    }

    /// Worker loop shared by manual trigger plumbing and the future scheduler.
    /// It exits cleanly when `cancellation` is requested. Invalid jobs are
    /// dropped after being logged; temporarily conflicting jobs are retried by
    /// `run_next_with_cancellation` after a short pause.
    pub async fn run_worker(&self, cancellation: CancellationToken) -> Result<()> {
        loop {
            if cancellation.is_cancelled() {
                return Ok(());
            }
            let cell_token = CancellationToken::new();
            let Some((job, guards)) = self.pop_queue(&cell_token)? else {
                if sleep_or_cancel(&cancellation, Duration::from_millis(100)).await {
                    return Ok(());
                }
                continue;
            };
            // Every queued cell gets its own token so the matrix stop button can
            // cancel one cell without stopping the worker. Link it to the worker
            // token so process shutdown still cascades into the executor.
            let link = {
                let parent = cancellation.clone();
                let child = cell_token.clone();
                tokio::spawn(async move {
                    parent.cancelled().await;
                    child.cancel();
                })
            };
            // Each observer owns only this worker's per-job cancellation token.
            let monitor = job.ops_id.clone().map(|id| {
                let token = cell_token.clone();
                let db = self.db.clone();
                tokio::spawn(async move {
                    loop {
                        let allowed = db.with(|c| {
                            let mut stmt=c.prepare_cached(
                                "SELECT 1 FROM ops_jobs WHERE id=?1 AND state IN ('queued','starting','running')"
                            )?;
                            Ok(stmt.exists([&id])?)
                        }).unwrap_or(false);
                        if !allowed {
                            token.cancel();
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
            });
            let result = self
                .run_cell_impl(job.clone(), cell_token.clone(), Some(guards))
                .await;
            link.abort();
            if let Some(task) = monitor {
                task.abort();
            }
            if let Some(id) = &job.ops_id {
                if let Err(e) = &result {
                    let reason = if cell_token.is_cancelled() {
                        "cancelled"
                    } else if e.to_string().contains("binary_changed") {
                        "binary_changed"
                    } else {
                        crate::ops::failure_reason(e)
                    };
                    self.db.with(|c| crate::ops::finish(c, id, reason))?;
                }
                continue;
            }
            if let Err(error) = &result {
                if error.downcast_ref::<CellAlreadyRunning>().is_some() {
                    tracing::debug!("duplicate queued request superseded by active run");
                    if sleep_or_cancel(&cancellation, Duration::from_millis(75)).await {
                        return Ok(());
                    }
                } else {
                    tracing::warn!(error = %error, "queued cell run failed");
                    let detail = format!(
                        "{} / {} / {} · {}",
                        job.environment_id, job.agent_id, job.provider_id, error
                    );
                    let _=self.db_call(move|c|{c.execute("INSERT INTO audit_log(at,actor_ip,action,detail) VALUES(?1,'','run_rejected',?2)",params![util::now_millis(),detail])?;Ok(())}).await;
                    self.emit_cell_event(
                        "run_rejected",
                        job.environment_id,
                        job.agent_id,
                        job.provider_id,
                        None,
                    );
                }
            }
        }
    }

    /// Spawn [`Orchestrator::run_worker`] on the current Tokio runtime.
    pub fn spawn_worker(
        self: &Arc<Self>,
        cancellation: CancellationToken,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let orchestrator = Arc::clone(self);
        tokio::spawn(async move {
            let mut workers = tokio::task::JoinSet::new();
            for _ in 0..orchestrator.config.max_concurrent {
                let runner = orchestrator.clone();
                let stop = cancellation.clone();
                workers.spawn(async move { runner.run_worker(stop).await });
            }
            while let Some(result) = workers.join_next().await {
                result??;
            }
            Ok(())
        })
    }

    fn pop_queue(
        &self,
        token: &CancellationToken,
    ) -> Result<Option<(CellRunRequest, ActiveGuards)>> {
        let mut queue = self
            .queue
            .lock()
            .map_err(|_| anyhow!("orchestrator queue lock poisoned"))?;
        let Some(job) = queue.front() else {
            return Ok(None);
        };
        let key = CellKey {
            environment_id: job.environment_id,
            agent_id: job.agent_id,
            provider_id: job.provider_id,
        };
        if self.cell_is_running(key.environment_id, key.agent_id, key.provider_id) {
            return Ok(None);
        }
        let guards = self.claim(key, token, job.reserved)?;
        Ok(queue.pop_front().map(|job| (job, guards)))
    }

    fn claim(
        &self,
        key: CellKey,
        token: &CancellationToken,
        reserved: i64,
    ) -> Result<ActiveGuards> {
        let cell = self.try_enter_cell(key)?;
        self.active_cells
            .lock()
            .map_err(|_| anyhow!("active cells"))?
            .insert(key, reserved);
        self.active_tokens
            .lock()
            .map_err(|_| anyhow!("token lock"))?
            .insert(key, token.clone());
        Ok((
            cell,
            CellTokenGuard {
                key,
                tokens: self.active_tokens.clone(),
            },
        ))
    }

    fn try_enter_cell(&self, key: CellKey) -> Result<CellGuard> {
        let mut active = self
            .active_cells
            .lock()
            .map_err(|_| anyhow!("active-cell lock poisoned"))?;
        ensure!(
            !active.contains_key(&key),
            CellAlreadyRunning {
                environment_id: key.environment_id,
                agent_id: key.agent_id,
                provider_id: key.provider_id,
            }
        );
        active.insert(key, 0);
        drop(active);
        Ok(CellGuard {
            key,
            active: Arc::clone(&self.active_cells),
        })
    }

    async fn db_call<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || db.with(f))
            .await
            .context("database task join")?
    }

    async fn run_cell_impl(
        &self,
        job: CellRunRequest,
        cancellation: CancellationToken,
        guards: Option<ActiveGuards>,
    ) -> Result<RunReport> {
        let CellRunRequest {
            environment_id,
            agent_id,
            provider_id,
            scenarios,
            trigger,
            recommended,
            expected_context,
            ops_id,
            diagnostic,
            reserved,
        } = job;
        let scenarios = dedupe_scenarios(scenarios);
        ensure!(!scenarios.is_empty(), "cannot run a cell with no scenarios");

        let key = CellKey {
            environment_id,
            agent_id,
            provider_id,
        };
        let (_cell_guard, _token_guard) = match guards {
            Some(guards) => guards,
            None => self.claim(key, &cancellation, reserved)?,
        };
        ensure!(
            !self.maintenance.load(std::sync::atomic::Ordering::SeqCst),
            "服务维护中"
        );
        let _permit: OwnedSemaphorePermit = self
            .concurrency
            .clone()
            .acquire_owned()
            .await
            .context("acquire orchestrator concurrency permit")?;

        if let Some(id) = &ops_id {
            self.db.with(|c| {
                crate::ops::verify(c, id)?;
                c.execute(
                    "UPDATE ops_jobs SET state='starting',updated=?1,version=version+1
                           WHERE id=?2 AND state='queued'",
                    params![util::now_millis(), id],
                )?;
                Ok(())
            })?;
        }
        let assembly = self
            .load_cell_assembly(environment_id, agent_id, provider_id)
            .await?;
        validate_assembly(
            &assembly,
            self.config.respect_paused || trigger != Trigger::Manual,
        )?;
        if let Some(expected) = expected_context {
            ensure!(expected == assembly.context, "任务排队期间目标已变更");
        }
        ensure!(assembly.environment.allow_inference, "推理已禁用");
        ensure!(
            crate::scheduler::free_disk_mb(&self.data_dir)
                .is_none_or(|mb| mb >= assembly.settings.min_free_disk_mb.max(0) as u64),
            "磁盘空间不足"
        );
        if trigger != Trigger::Manual {
            ensure!(assembly.auto_allowed, "自动调度已关闭");
        }
        ensure!(!cancellation.is_cancelled(), "任务已取消");

        // A routing resource must not be tested concurrently by two CLIs.
        let share = assembly
            .target
            .as_ref()
            .map(|t| {
                if t.share_id.is_empty() {
                    t.base_url.clone()
                } else {
                    t.share_id.clone()
                }
            })
            .unwrap_or_default();
        let gate = {
            let mut gates = self
                .share_gates
                .lock()
                .map_err(|_| anyhow!("share gates lock"))?;
            gates.retain(|_, weak| weak.strong_count() > 0);
            let entry = gates.entry((environment_id, share)).or_default();
            let gate = entry
                .upgrade()
                .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
            *entry = Arc::downgrade(&gate);
            gate
        };
        let _share_guard = tokio::select! {
            guard=gate.lock()=>guard,
            _=cancellation.cancelled()=>bail!("任务已取消"),
        };
        let current = self
            .load_cell_assembly(environment_id, agent_id, provider_id)
            .await?;
        ensure!(
            assembly.context == current.context && current.environment.allow_inference,
            "目标或授权已变更"
        );
        validate_assembly(&current, trigger != Trigger::Manual)?;
        if trigger != Trigger::Manual {
            ensure!(current.auto_allowed, "已退出自动调度");
        }
        self.db_call(move |c| check_share(c, environment_id, provider_id, util::now_millis()))
            .await?;
        let temporary = if let Some(id) = &ops_id {
            self.db.with(|c| crate::ops::verify(c, id))?
        } else {
            false
        };
        let mut detected_version = None;
        let mut version_error = None;
        match detect_agent_version(&assembly.agent, assembly.machine.as_ref()).await {
            Ok(detected) => {
                if let Some(id) = &ops_id {
                    self.db.with(|c| {
                        crate::ops::verify_binary(
                            c,
                            id,
                            &assembly.agent.last_binary_sha256,
                            &detected.binary_sha256,
                            &detected.version,
                        )
                    })?;
                } else {
                    self.persist_detected_version(&assembly, &detected).await?;
                }
                detected_version = Some(detected);
            }
            Err(error) => {
                version_error = Some(error.to_string());
            }
        }

        let mut snapshot = CellSnapshot::from_assembly(&assembly, detected_version.as_ref());
        snapshot.recommended = recommended;
        snapshot.ops_id = ops_id;
        snapshot.diagnostic = diagnostic;
        snapshot.temporary = temporary;
        ensure!(!cancellation.is_cancelled(), "cancelled");
        let initial = self
            .insert_initial_rows(&assembly, &snapshot, &scenarios, trigger)
            .await?;
        if !diagnostic {
            self.emit_cell_event(
                "run_started",
                environment_id,
                agent_id,
                provider_id,
                Some(initial.run_id),
            );
        }
        let run_started_at = util::now_millis();
        let mut execution_error = version_error.clone();

        let mut evidence = if let Some(error) = version_error.clone() {
            scenarios
                .iter()
                .copied()
                .map(|scenario| {
                    ScenarioEvidence::error_before_start(
                        scenario,
                        "spawn_failed",
                        format!("version detection failed: {error}"),
                    )
                })
                .collect::<Vec<_>>()
        } else {
            self.execute_scenarios(
                &assembly,
                &snapshot,
                initial.run_id,
                initial.cell_result_id,
                &scenarios,
                &cancellation,
                &mut execution_error,
            )
            .await
        };

        // Defensive invariant: every requested scenario has exactly one row,
        // even if a future refactor exits the execution loop early.
        if evidence.len() < scenarios.len() {
            for scenario in scenarios.iter().copied().skip(evidence.len()) {
                evidence.push(ScenarioEvidence::error_before_start(
                    scenario,
                    "interrupted",
                    "scenario was not started".to_string(),
                ));
            }
        }

        let report = self
            .finalize_cell(
                &assembly,
                &snapshot,
                initial.run_id,
                initial.cell_result_id,
                run_started_at,
                evidence,
                execution_error,
            )
            .await?;
        if !diagnostic && snapshot.ops_id.is_some() {
            if let Some(detected) = detected_version {
                self.persist_detected_version(&assembly, &detected).await?;
            }
        }
        Ok(report)
    }

    fn emit_cell_event(
        &self,
        kind: &str,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
        run_id: Option<i64>,
    ) {
        if let Some(events) = &self.config.events {
            let payload = serde_json::json!({
                "type": kind,
                "environment_id": environment_id,
                "agent_id": agent_id,
                "provider_id": provider_id,
                "run_id": run_id,
            })
            .to_string();
            let _ = events.send(payload);
        }
    }

    async fn load_cell_assembly(
        &self,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
    ) -> Result<CellAssembly> {
        self.db_call(move |conn| {
            let environment = store::get_environment(conn, environment_id)?
                .ok_or_else(|| anyhow!("environment {environment_id} not found"))?;
            let agent = store::get_agent(conn, agent_id)?
                .ok_or_else(|| anyhow!("agent {agent_id} not found"))?;
            let provider = store::get_provider(conn, provider_id)?
                .ok_or_else(|| anyhow!("provider {provider_id} not found"))?;
            let target = store::get_target_by_pair(conn, provider_id, environment_id)?;
            let settings = store::load_settings(conn)?;
            let machine = store::machine_for_agent(conn, agent_id)?;
            let availability = matrix::cell_availability(&environment, &agent, target.as_ref());
            let auto_allowed = matrix::is_native_pair(&agent, &provider)
                && store::cell_auto_states(conn, environment_id)?.get(&(agent_id, provider_id))
                    != Some(&false);
            Ok(CellAssembly {
                auto_allowed,
                context: store::execution_context(conn, environment_id, agent_id, provider_id)?,
                environment,
                agent,
                machine,
                provider_enabled: provider.enabled,
                zen: provider.provider_type == "opencode_zen",
                target,
                settings,
                availability,
            })
        })
        .await
    }

    async fn persist_detected_version(
        &self,
        assembly: &CellAssembly,
        detected: &DetectedVersion,
    ) -> Result<()> {
        let agent_id = assembly.agent.id;
        let env = assembly.environment.id;
        let provider = assembly.target.as_ref().context("未配置目标")?.provider_id;
        let expected = assembly.context.clone();
        let detected = detected.clone();
        let now = util::now_millis();
        self.db_call(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn,rusqlite::TransactionBehavior::Immediate)?;
            ensure!(store::execution_context(&tx,env,agent_id,provider)?==expected,"执行配置已变化");let (current_version, current_sha): (String, String) = tx.query_row(
                "SELECT last_version, last_binary_sha256 FROM agents WHERE id = ?1",
                [agent_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let changed = current_version != detected.version
                || current_sha != detected.binary_sha256;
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
            // Only a changed fingerprint alters freshness markers in public views;
            // merely re-checking the same version must not invalidate embeds.
            if changed {
                store::bump_all_revisions(&tx)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    async fn insert_initial_rows(
        &self,
        assembly: &CellAssembly,
        snapshot: &CellSnapshot,
        scenarios: &[Scenario],
        trigger: Trigger,
    ) -> Result<InitialRows> {
        let now = util::now_millis();
        let environment_id = assembly.environment.id;
        let agent_id = assembly.agent.id;
        let provider_id = assembly.target.as_ref().map(|t| t.provider_id).unwrap_or(0);
        let scope = if snapshot.recommended {
            format!("cell:{agent_id}:{provider_id} · Zen 推荐连接")
        } else {
            format!("cell:{agent_id}:{provider_id}")
        };
        let expected = assembly.context.clone();
        let a = &assembly.agent;
        let template_digest = crate::ops::digest(serde_json::to_vec(&(
            &a.args_template,
            &a.continue_template,
            &a.env_template,
            &a.files_template,
        ))?);
        let mut info = json!({
            "validator_version":env!("CARGO_PKG_VERSION"),"judgement_version":2,
            "agent":{"version":snapshot.agent_version,"binary_sha256":snapshot.binary_sha256,
                "binary":a.binary_path,"backend":if assembly.machine.is_some(){"ssh"}else{"local"},
                "machine_ref":assembly.machine.as_ref().map(|m|m.id),
                "template_sha256":template_digest,"parser":a.output_format.as_str()},
            "target":{"share_id":snapshot.share_id,"protocol":snapshot.protocol,
                "configured_model":snapshot.model,"rendered_base_url":crate::ops::evidence::endpoint(&snapshot.base_url),
                "router":crate::ops::evidence::endpoint(&assembly.environment.router_url),
                "revision":assembly.context,"reconciliation_configured":!assembly.environment.read_token.is_empty()&&!assembly.environment.router_url.is_empty(),
                "credential":{"source":if assembly.target.as_ref().is_some_and(|t|!t.api_key.trim().is_empty()){"target"}else{"environment_default"},
                    "scope":if snapshot.temporary{"share_model"}else{"unknown"},"temporary":snapshot.temporary}}
        });
        let purpose = if snapshot.diagnostic {
            "diagnostic"
        } else {
            "matrix"
        };
        let scenario_csv = Scenario::list_to_csv(scenarios);
        let trigger = trigger.as_str().to_string();
        let snapshot = snapshot.clone();
        let actor_ip = self.config.actor_ip.clone();
        let scenario_names = scenarios
            .iter()
            .map(|scenario| scenario.as_str())
            .collect::<Vec<_>>();

        self.db_call(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn,rusqlite::TransactionBehavior::Immediate)?;
            ensure!(store::execution_context(&tx,environment_id,agent_id,provider_id)?==expected,"测试配置已变更");
            tx.execute(
                "INSERT INTO runs (
                   environment_id, scope, scenarios, trigger, status, total, completed,
                   router_version, note, created_at, started_at,purpose
                 ) VALUES (?1,?2,?3,?4,?5,1,0,'','',?6,?6,?7)",
                params![
                    environment_id,
                    scope,
                    scenario_csv,
                    trigger,
                    RunStatus::Running.as_str(),
                    now,purpose,
                ],
            )?;
            let run_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO cell_results (
                   run_id, environment_id, agent_id, provider_id, status, summary,
                   agent_version, binary_sha256, protocol, model, base_host, share_id,
                   router_version, started_at, created_at, cli_mode, judgement_version,purpose
                 ) VALUES (?1,?2,?3,?4,?5,'',?6,?7,?8,?9,?10,?11,'',?12,?12,?13,2,?14)",
                params![
                    run_id,
                    environment_id,
                    agent_id,
                    provider_id,
                    CellStatus::Running.as_str(),
                    snapshot.agent_version,
                    snapshot.binary_sha256,
                    snapshot.protocol,
                    snapshot.model,
                    snapshot.base_host,
                    snapshot.share_id,
                    now,
                    if snapshot.recommended { "recommended" } else { "default" },purpose,
                ],
            )?;
            let cell_result_id = tx.last_insert_rowid();
            if let Some(id)=&snapshot.ops_id{
                crate::ops::verify(&tx,id)?;
                info["target"]["credential"]["ref"]=json!(crate::ops::evidence::fingerprint(&tx,&snapshot.api_key)?);
                info["target"]["provider_type"]=json!(store::get_provider(&tx,provider_id)?.context("provider")?.provider_type);
                tx.execute("UPDATE ops_jobs SET run_id=?1,state='running',snapshot=?2,updated=?3,version=version+1 WHERE id=?4",params![run_id,info.to_string(),now,id])?;
            }
            if !snapshot.diagnostic{store::bump_revision(&tx, environment_id)?;}
            let detail = json!({
                "run_id": run_id,
                "cell_result_id": cell_result_id,
                "environment_id": environment_id,
                "agent_id": agent_id,
                "provider_id": provider_id,
                "scenarios": scenario_names,
                "trigger": trigger,
            })
            .to_string();
            tx.execute(
                "INSERT INTO audit_log (at, actor_ip, action, detail) VALUES (?1, ?2, 'run_started', ?3)",
                params![now, actor_ip, detail],
            )?;
            tx.commit()?;
            Ok(InitialRows {
                run_id,
                cell_result_id,
            })
        })
        .await
    }

    async fn configure_zen(
        &self,
        assembly: &CellAssembly,
        snapshot: &CellSnapshot,
        templates: &mut CommandTemplates,
    ) -> Result<()> {
        use rusqlite::OptionalExtension;
        ensure!(assembly.zen, "推荐连接仅适用于 OpenCode Zen");
        let app = crate::seed::zen_preset_app(&assembly.agent)
            .context("当前模板与内置版本不同，已保留自定义设置，未运行推荐配置")?;
        let env = assembly.environment.id;
        let share = snapshot.share_id.clone();
        let (provider, base) = self
            .db_call(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT provider_id, base_url FROM zen_share_bindings
                 WHERE environment_id=?1 AND share_id=?2 AND app=?3",
                        params![env, share, app],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                    )
                    .optional()?;
                Ok(row)
            })
            .await?
            .context("未获取当前 App 的远端绑定，请同步支持分 App 绑定的 Router")?;
        ensure!(
            base.trim_end_matches('/') == snapshot.base_url.trim_end_matches('/'),
            "当前目标与导入的 Share 地址不一致"
        );
        super::zen::Scope {
            router: &assembly.environment.router_url,
            base: &base,
            share: &snapshot.share_id,
            provider: &provider,
            app,
            model: &snapshot.model,
            version: &snapshot.agent_version,
        }
        .configure(&snapshot.api_key, templates)
        .await
    }

    /// Attach a running tap. Must be called before the worker starts.
    pub fn set_tap(&mut self, tap: crate::runner::tap::Tap) {
        self.tap = Some(tap);
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_scenarios(
        &self,
        assembly: &CellAssembly,
        snapshot: &CellSnapshot,
        run_id: i64,
        cell_result_id: i64,
        scenarios: &[Scenario],
        cancellation: &CancellationToken,
        execution_error: &mut Option<String>,
    ) -> Vec<ScenarioEvidence> {
        let mut out = Vec::with_capacity(scenarios.len());
        let mut secrets = collect_configured_secrets(assembly);
        let mut templates = command_templates_from_agent(&assembly.agent, assembly.zen);
        if snapshot.recommended {
            if let Err(error) = self.configure_zen(assembly, snapshot, &mut templates).await {
                let detail = redact_text(&error.to_string(), &secrets);
                *execution_error = Some(detail.clone());
                return scenarios
                    .iter()
                    .map(|&scenario| {
                        ScenarioEvidence::error_before_start(
                            scenario,
                            "zen_preflight",
                            detail.clone(),
                        )
                    })
                    .collect();
            }
        }
        let base_context = TemplateContext {
            model: snapshot.model.clone(),
            base_url: snapshot.base_url.clone(),
            api_key: snapshot.api_key.clone(),
            agent_key: assembly.agent.router_agent_key.trim().to_string(),
            ..TemplateContext::default()
        };
        let binary_path = PathBuf::from(&assembly.agent.binary_path);
        let timeout = if assembly.agent.timeout_secs > 0 {
            Duration::from_secs(assembly.agent.timeout_secs as u64)
        } else {
            crate::runner::executor::DEFAULT_TIMEOUT
        };

        let mut limited = false;
        for &scenario in scenarios {
            if cancellation.is_cancelled() {
                out.push(ScenarioEvidence::cancelled_before_start(scenario));
                continue;
            }
            if limited {
                out.push(ScenarioEvidence::not_started(
                    scenario,
                    StepStatus::Skipped,
                    if assembly.zen {
                        "skipped:zen_rate_limit"
                    } else {
                        "skipped:rate_limit"
                    },
                    "前一场景已触发限流，本轮不再发送生成请求。".into(),
                    String::new(),
                ));
                continue;
            }

            let mut previous_processes = 0;
            for attempt in 0..=assembly.settings.retry_on_error.clamp(0, 5) {
                match self
                    .execute_one_scenario(
                        assembly,
                        snapshot,
                        &base_context,
                        &templates,
                        &binary_path,
                        timeout,
                        run_id,
                        cell_result_id,
                        scenario,
                        cancellation,
                        &mut secrets,
                    )
                    .await
                {
                    Ok(mut result) => {
                        result.attempts += attempt;
                        result.process_count += previous_processes;
                        if !assembly.zen
                            && result.reason_code == "upstream_unavailable"
                            && attempt < assembly.settings.retry_on_error.clamp(0, 5)
                        {
                            previous_processes = result.process_count;
                            if !sleep_or_cancel(
                                cancellation,
                                Duration::from_secs(
                                    assembly.settings.retry_backoff_secs.clamp(1, 86400) as u64,
                                ),
                            )
                            .await
                            {
                                continue;
                            }
                        }
                        limited = result.reason_code == "rate_limited";
                        out.push(result);
                    }
                    Err(error) => {
                        let text = redact_text(&error.to_string(), &secrets);
                        if execution_error.is_none() {
                            *execution_error = Some(redact_text(&text, &secrets));
                        }
                        out.push(ScenarioEvidence::error_before_start(
                            scenario,
                            if text.contains("diagnostic lease denied") {
                                "lease_denied"
                            } else {
                                "interrupted"
                            },
                            format!("orchestrator error: {text}"),
                        ));
                    }
                }
                break;
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_one_scenario(
        &self,
        assembly: &CellAssembly,
        snapshot: &CellSnapshot,
        base_context: &TemplateContext,
        templates: &CommandTemplates,
        binary_path: &Path,
        timeout: Duration,
        run_id: i64,
        cell_result_id: i64,
        scenario: Scenario,
        cancellation: &CancellationToken,
        secrets: &mut Vec<String>,
    ) -> Result<ScenarioEvidence> {
        let attempt_id = uuid::Uuid::new_v4();
        let limited_until = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let tap_turn = Arc::new(std::sync::atomic::AtomicI64::new(1));
        let spec = ScenarioSpec::new(scenario);
        let mut scenario_templates = templates.clone();
        if scenario == Scenario::Tool {
            append_tool_secret_file(&mut scenario_templates, &spec.expected);
        }

        // Render once before execution with the exact sandbox paths that
        // Executor::run_scenario will apply. Besides validating the template,
        // this lets us collect sensitive rendered environment values without
        // changing the executor interface.
        let sandbox = self.executor.scenario_sandbox_paths_for(
            run_id,
            scenario,
            attempt_id,
            assembly.machine.as_ref(),
        );
        let mut pre_context = base_context.clone();
        pre_context.prompt = spec.first_prompt.clone();
        pre_context.home = sandbox.home.to_string_lossy().into_owned();
        pre_context.workdir = sandbox.work.to_string_lossy().into_owned();
        pre_context.cache = sandbox.cache.to_string_lossy().into_owned();
        let pre_rendered = scenario_templates
            .render(&pre_context)
            .context("render scenario command template")?;
        collect_rendered_env_secrets(&pre_rendered, secrets);

        if scenario == Scenario::MultiTurn && pre_rendered.continue_argv.is_none() {
            return Ok(ScenarioEvidence::skipped_no_continue(
                scenario,
                spec.expected,
            ));
        }

        // Pre-insert the scenario_results row as running so the tap can
        // attribute exchanges to it (http_exchanges.scenario_result_id is a
        // strict foreign key). finalize_cell updates this row in place.
        let expected_for_insert = spec.expected.clone();
        let scenario_name = scenario.as_str().to_string();
        let reservations = self.active_cells.clone();
        let key = CellKey {
            environment_id: assembly.environment.id,
            agent_id: assembly.agent.id,
            provider_id: snapshot.provider_id,
        };
        let ops = snapshot.ops_id.clone();
        let scenario_result_id = self.db_call(move |conn| {
            use crate::scheduler::Clock;
            let tx=rusqlite::Transaction::new_unchecked(conn,rusqlite::TransactionBehavior::Immediate)?;
            let now=util::now_millis();
            check_share(&tx,key.environment_id,key.provider_id,now)?;
            let day=crate::scheduler::SystemClock.local_day_start_millis(now);
            let used:i64=tx.query_row("SELECT coalesce(sum(units),0) FROM invocation_debits WHERE at>=?1",[day],|r|r.get(0))?;
            let budget=store::load_settings(&tx)?.daily_invocation_budget;
            ensure!(used+if scenario==Scenario::MultiTurn {2}else{1}<=budget,"今日调用预算不足");
            ensure!(tx.prepare("SELECT 1 FROM bound_results c JOIN environments e ON e.id=c.environment_id JOIN agents a ON a.id=c.agent_id JOIN providers p ON p.id=c.provider_id WHERE c.id=?1 AND e.allow_inference AND a.enabled AND p.enabled")?.exists([cell_result_id])?,"配置已变更，停止后续探测");
            let id=if tx.execute("UPDATE scenario_results SET attempts=attempts+1,expected=?3 WHERE cell_result_id=?1 AND scenario=?2 AND status='running'",params![cell_result_id,scenario_name,expected_for_insert])?>0 {
                tx.query_row("SELECT id FROM scenario_results WHERE cell_result_id=?1 AND scenario=?2 AND status='running'",params![cell_result_id,scenario_name],|r|r.get::<_,i64>(0))?
            } else {
                tx.execute("INSERT INTO scenario_results(cell_result_id,scenario,status,expected,created_at) VALUES(?1,?2,'running',?3,?4)",params![cell_result_id,scenario_name,expected_for_insert,now])?;
                tx.last_insert_rowid()
            };
            if let Some(job)=ops{crate::ops::verify(&tx,&job)?;
                tx.execute("INSERT INTO ops_attempts(id,scenario_id,started) VALUES(?1,?2,?3)",params![attempt_id.to_string(),id,now])?;
            }
            tx.commit()?;
            if let Some(left)=reservations.lock().map_err(|_|anyhow!("reservations"))?.get_mut(&key) {
                *left=(*left-if scenario==Scenario::MultiTurn{2}else{1}).max(0);
            }
            Ok(id)
        }).await?;

        let mut context = base_context.clone();
        context.prompt = spec.first_prompt.clone();
        let lease = if snapshot.temporary {
            ensure!(
                snapshot.api_key == assembly.environment.default_api_key,
                "unsupported credential"
            );
            let lease = crate::ops::lease::Lease::issue(
                &assembly.environment.router_url,
                &snapshot.share_id,
                &snapshot.api_key,
                &snapshot.protocol,
                &snapshot.model,
            )
            .await
            .map_err(|_| anyhow!("diagnostic lease denied"))?;
            context.api_key = lease.token.clone();
            secrets.push(lease.token.clone());
            Some(lease)
        } else {
            None
        };
        let mut tap_token = None;
        let mut tunnel = None;
        let mut capture = "disabled";
        if (assembly.machine.is_none() && assembly.agent.use_tap) || snapshot.diagnostic {
            if let Some(machine) = &assembly.machine {
                capture = "unavailable_remote";
                if std::env::var("TSV_OPS_SSH_TAP").as_deref() == Ok("1") {
                    if let Some(tap) = &self.tap {
                        tunnel = super::ssh::reverse_tap(machine, tap.port()).await.ok();
                    }
                }
            }
        }
        if (assembly.machine.is_none() && (assembly.agent.use_tap || snapshot.diagnostic))
            || tunnel.is_some()
        {
            if let Some(tap) = &self.tap {
                let token = tap
                    .register(crate::runner::tap::TapTarget {
                        base_url: if snapshot.diagnostic
                            && assembly.agent.protocol.as_str() == "chat"
                        {
                            base_context
                                .base_url
                                .trim_end_matches('/')
                                .strip_suffix("/v1")
                                .unwrap_or(&base_context.base_url)
                                .to_string()
                        } else {
                            base_context.base_url.clone()
                        },
                        protocol: snapshot.protocol.clone(),
                        scenario_result_id,
                        attempt: snapshot.ops_id.as_ref().map(|_| attempt_id.to_string()),
                        limited_until: limited_until.clone(),
                        turn: tap_turn.clone(),
                        secrets: secrets.clone(),
                    })
                    .await;
                let port = tunnel.as_ref().map_or(tap.port(), |v| v.0);
                capture = if tunnel.is_some() {
                    "ssh_tap"
                } else {
                    "local_tap"
                };
                context.base_url = format!("http://127.0.0.1:{port}/{token}");
                secrets.push(token.clone());
                tap_token = Some((tap.clone(), token));
            }
        }
        let request = ScenarioRunRequest {
            attempt_id,
            limited_until: limited_until.clone(),
            tap_turn,
            run_id,
            scenario,
            binary_path: binary_path.to_path_buf(),
            templates: scenario_templates,
            context,
            turn2_prompt: spec.second_prompt.clone(),
            output_format: assembly.agent.output_format,
            timeout,
            cancel: Some(cancellation.receiver()),
            machine: assembly.machine.clone(),
        };
        let recorder = snapshot
            .ops_id
            .as_ref()
            .map(|job| crate::ops::evidence::Recorder {
                job: job.clone(),
                db: self.db.clone(),
                binary: assembly.agent.binary_path.clone(),
                attempt: attempt_id.to_string(),
                secrets: secrets.clone(),
                capture,
                timeout: timeout.as_millis() as u64,
            });
        let run = self.executor.run_recorded(request, recorder.as_ref()).await;
        drop(tunnel);
        if let Some(lease) = lease {
            lease.revoke().await;
        }
        if let Some((tap, token)) = &tap_token {
            tap.unregister(token).await;
        }
        let run = run.context("execute scenario process")?;

        let mut artifact_paths = std::collections::HashMap::new();
        for outcome in scenario_outcomes(&run) {
            if recorder.is_some() {
                continue;
            }
            let artifact_key = format!(
                "{}-{}-{attempt_id}-turn{}",
                cell_result_id,
                scenario.as_str(),
                outcome.turn
            );
            let persisted = self
                .executor
                .persist_artifacts(
                    ArtifactInput {
                        run_id,
                        artifact_key: &artifact_key,
                        binary_path,
                        outcome,
                    },
                    secrets.as_slice(),
                )
                .await
                .context("persist scenario artifacts")?;
            artifact_paths.insert(
                outcome.turn,
                relative_display_path(&self.data_dir, &persisted.stdout_public_excerpt),
            );
        }

        let mut judgement = judge_scenario_run(scenario, &run, &spec.expected);
        let mut until = limited_until.load(std::sync::atomic::Ordering::SeqCst);
        if until > 0 && judgement.reason_code != "rate_limited" {
            judgement = Judgement::new(StepStatus::Error, "rate_limited", "Tap HTTP 429");
        }
        if judgement.reason_code == "rate_limited" {
            for outcome in scenario_outcomes(&run) {
                if recorder.is_some() {
                    continue;
                }
                for text in [outcome.stderr_text(), outcome.stdout_text()] {
                    for line in text.lines() {
                        if let Some((key, value)) = line.split_once(':') {
                            if key.trim().eq_ignore_ascii_case("retry-after") {
                                until = until
                                    .max(super::tap::retry_deadline(value).unwrap_or_default());
                            }
                        }
                    }
                }
            }
            if until > util::now_millis() {
                let share = snapshot.share_id.clone();
                let env = assembly.environment.id;
                self.db_call(move|conn|{
                    conn.execute("INSERT INTO share_cooldowns(environment_id,share_id,until_ms) VALUES(?1,?2,?3) ON CONFLICT(environment_id,share_id) DO UPDATE SET until_ms=max(until_ms,excluded.until_ms)",params![env,share,until])?;
                    Ok(())
                }).await?;
            }
        }
        if recorder.is_some() {
            self.db.with(|c|{c.execute("UPDATE ops_attempts SET finished=?1,verdict=?2,reason=?3,continuation=?4 WHERE id=?5",params![util::now_millis(),judgement.status.as_str(),judgement.reason_code,format!("{:?}",run.turn2_disposition),attempt_id.to_string()])?;Ok(())})?;
        }
        let outcome_status = judgement.status;
        let evidence = ScenarioEvidence::from_execution(
            scenario,
            spec.expected,
            &run,
            judgement,
            binary_path,
            &artifact_paths,
            secrets,
        );

        // Executor sandboxes are per-scenario working state, not evidence.
        // Evidence has already been copied into artifacts and excerpts above,
        // so apply the configured retention policy here. Cleanup is
        // best-effort: a filesystem cleanup problem must not rewrite an
        // otherwise valid validation outcome.
        if recorder.is_some()
            || !should_keep_sandbox(&assembly.settings.keep_sandboxes, outcome_status)
        {
            if let Some(machine) = &assembly.machine {
                if let Err(error) = crate::runner::ssh::remove_remote_dir(
                    machine,
                    &run.turn1.sandbox.root.to_string_lossy(),
                )
                .await
                {
                    tracing::warn!(
                        path = %run.turn1.sandbox.root.display(),
                        machine = %machine.ip,
                        error = %error,
                        "failed to clean remote scenario sandbox"
                    );
                }
            } else if let Err(error) = tokio::fs::remove_dir_all(&run.turn1.sandbox.root).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        path = %run.turn1.sandbox.root.display(),
                        error = %error,
                        "failed to clean scenario sandbox"
                    );
                }
            }
        }

        Ok(evidence)
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_cell(
        &self,
        assembly: &CellAssembly,
        snapshot: &CellSnapshot,
        run_id: i64,
        cell_result_id: i64,
        run_started_at: i64,
        evidence: Vec<ScenarioEvidence>,
        execution_error: Option<String>,
    ) -> Result<RunReport> {
        let outcomes = evidence
            .iter()
            .map(|item| {
                ScenarioOutcome::new(
                    item.scenario,
                    item.status,
                    item.reason_code.clone(),
                    item.attempts,
                )
            })
            .collect::<Vec<_>>();
        let (conclusion, summary) = matrix::summarize_scenarios(&outcomes);
        let finished_at = util::now_millis();
        let duration_ms = finished_at.saturating_sub(run_started_at);
        let (input_tokens, output_tokens) = sum_usage(&evidence);
        let run_status = if conclusion == CellStatus::Cancelled {
            RunStatus::Cancelled
        } else {
            RunStatus::Done
        };
        let actor_ip = self.config.actor_ip.clone();
        let environment_id = assembly.environment.id;
        let agent_id = assembly.agent.id;
        let provider_id = snapshot.provider_id;
        let report_scenarios = evidence
            .iter()
            .map(ScenarioEvidence::report)
            .collect::<Vec<_>>();
        let report_error = execution_error.clone();
        let snapshot = snapshot.clone();
        let summary_for_db = summary.clone();
        let report_error_for_db = report_error.clone();
        let diagnostic = snapshot.diagnostic;

        self.db_call(move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn,rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE cell_results SET
                   status = ?2, summary = ?3, agent_version = ?4, binary_sha256 = ?5,
                   protocol = ?6, model = ?7, base_host = ?8, share_id = ?9,
                   input_tokens = ?10, output_tokens = ?11, finished_at = ?12,
                   duration_ms = ?13
                 WHERE id = ?1",
                params![
                    cell_result_id,
                    conclusion.as_str(),
                    summary_for_db,
                    snapshot.agent_version,
                    snapshot.binary_sha256,
                    snapshot.protocol,
                    snapshot.model,
                    snapshot.base_host,
                    snapshot.share_id,
                    input_tokens,
                    output_tokens,
                    finished_at,
                    duration_ms,
                ],
            )?;
            let now = util::now_millis();
            for item in &evidence {
                let updated = tx.execute(
                    "UPDATE scenario_results SET
                       status = ?3, reason_code = ?4, detail = ?5, attempts = max(attempts,?6),
                       exit_code = ?7, duration_ms = ?8, command = ?9, expected = ?10,
                       assistant_text = ?11, tool_calls = ?12, stdout_excerpt = ?13,
                       stderr_excerpt = ?14, artifact_path = ?15, process_count = ?16,
                       warning_count = ?17, terminal_request_id = ?18, finished_at = ?19,
                       metadata_warning_count = ?20
                     WHERE cell_result_id = ?1 AND scenario = ?2",
                    params![
                        cell_result_id,
                        item.scenario.as_str(),
                        item.status.as_str(),
                        item.reason_code,
                        item.detail,
                        item.attempts,
                        item.exit_code,
                        item.duration_ms,
                        item.command,
                        item.expected,
                        item.assistant_text,
                        item.tool_calls,
                        item.stdout_excerpt,
                        item.stderr_excerpt,
                        item.artifact_path,
                        item.process_count,
                        item.warning_count,
                        item.terminal_request_id,
                        item.finished_at,
                        item.metadata_warning_count,
                    ],
                )?;
                if updated == 0 {
                    tx.execute(
                        "INSERT INTO scenario_results (
                           cell_result_id, scenario, status, reason_code, detail, attempts,
                           exit_code, duration_ms, command, expected, assistant_text, tool_calls,
                           stdout_excerpt, stderr_excerpt, artifact_path, created_at
                         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                        params![
                            cell_result_id,
                            item.scenario.as_str(),
                            item.status.as_str(),
                            item.reason_code,
                            item.detail,
                            item.attempts,
                            item.exit_code,
                            item.duration_ms,
                            item.command,
                            item.expected,
                            item.assistant_text,
                            item.tool_calls,
                            item.stdout_excerpt,
                            item.stderr_excerpt,
                            item.artifact_path,
                            now,
                        ],
                    )?;
                }
            }
            tx.execute(
                "UPDATE runs SET status = ?2, completed = 1, finished_at = ?3 WHERE id = ?1",
                params![run_id, run_status.as_str(), finished_at],
            )?;
            if !diagnostic{store::bump_revision(&tx, environment_id)?;}
            tx.execute("UPDATE ops_jobs SET state=CASE WHEN ?1='cancelled' THEN 'cancelled' ELSE 'completed' END,updated=?2,version=version+1 WHERE run_id=?3",params![conclusion.as_str(),finished_at,run_id])?;
            let detail = json!({
                "run_id": run_id,
                "cell_result_id": cell_result_id,
                "environment_id": environment_id,
                "agent_id": agent_id,
                "provider_id": provider_id,
                "conclusion": conclusion.as_str(),
                "orchestrator_error": report_error_for_db.is_some(),
            })
            .to_string();
            tx.execute(
                "INSERT INTO audit_log (at, actor_ip, action, detail) VALUES (?1, ?2, 'run_finished', ?3)",
                params![finished_at, actor_ip, detail],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;

        if let Some(events) = self.config.events.as_ref().filter(|_| !diagnostic) {
            let payload = serde_json::json!({
                "type": "run_finished",
                "run_id": run_id,
                "cell_result_id": cell_result_id,
                "environment_id": environment_id,
                "agent_id": agent_id,
                "provider_id": provider_id,
                "conclusion": conclusion.as_str(),
            })
            .to_string();
            let _ = events.send(payload);
        }

        Ok(RunReport {
            run_id,
            cell_result_id,
            scenarios: report_scenarios,
            conclusion,
            summary,
            error: report_error,
        })
    }
}

fn dedupe_scenarios(scenarios: Vec<Scenario>) -> Vec<Scenario> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for scenario in scenarios {
        if seen.insert(scenario) {
            out.push(scenario);
        }
    }
    out
}

async fn sleep_or_cancel(cancellation: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = cancellation.cancelled() => true,
    }
}

struct CellAssembly {
    context: String,
    auto_allowed: bool,
    environment: Environment,
    agent: Agent,
    machine: Option<Machine>,
    provider_enabled: bool,
    zen: bool,
    target: Option<Target>,
    settings: Settings,
    availability: CellAvailability,
}

pub(crate) fn check_share(
    c: &rusqlite::Connection,
    env: i64,
    provider: i64,
    now: i64,
) -> Result<()> {
    ensure!(!c.prepare_cached("SELECT 1 FROM targets t JOIN share_cooldowns s ON s.environment_id=t.environment_id AND s.share_id=t.share_id WHERE t.environment_id=?1 AND t.provider_id=?2 AND s.until_ms>?3")?.exists(params![env,provider,now])?,"上游限流，请等待 Retry-After 结束");
    // Manually configured legacy targets may have no corresponding directory row.
    let mut stmt=c.prepare_cached("SELECT s.present AND s.can_invoke AND (s.share_status='' OR s.share_status='active'),s.expires_at FROM targets t JOIN providers p ON p.id=t.provider_id JOIN share_cards s ON s.environment_id=t.environment_id AND s.share_id=t.share_id AND s.provider_type=p.provider_type WHERE t.environment_id=?1 AND t.provider_id=?2")?;
    let mut rows = stmt.query(params![env, provider])?;
    if let Some(row) = rows.next()? {
        ensure!(
            row.get::<_, bool>(0)?
                && !crate::router_import::expired(&row.get::<_, String>(1)?, now),
            "Share 已过期或权限已撤回，请同步目录"
        );
    }
    Ok(())
}

fn validate_assembly(assembly: &CellAssembly, respect_paused: bool) -> Result<()> {
    ensure!(
        !(respect_paused && assembly.settings.paused),
        "validator is paused"
    );
    ensure!(
        assembly.agent.enabled,
        "agent {} is disabled",
        assembly.agent.id
    );
    ensure!(assembly.provider_enabled, "provider is disabled");
    match assembly.availability {
        CellAvailability::Runnable => Ok(()),
        CellAvailability::NotConfigured => bail!("cell is not configured"),
        CellAvailability::NotApplicable => bail!("cell is not applicable for this agent protocol"),
    }
}

#[derive(Clone)]
struct CellSnapshot {
    ops_id: Option<String>,
    diagnostic: bool,
    temporary: bool,
    recommended: bool,
    provider_id: i64,
    base_url: String,
    api_key: String,
    model: String,
    base_host: String,
    share_id: String,
    protocol: String,
    agent_version: String,
    binary_sha256: String,
}

impl CellSnapshot {
    fn from_assembly(assembly: &CellAssembly, detected: Option<&DetectedVersion>) -> Self {
        let target = assembly
            .target
            .as_ref()
            .expect("runnable cells always have a target");
        let base_url = resolve_agent_base_url(
            &target.effective_base_url(&assembly.environment),
            assembly.agent.router_agent_key.trim(),
        )
        .expect("matrix availability already accepted the base URL");
        let api_key = target.effective_api_key(&assembly.environment);
        let model = target.model_for(assembly.agent.protocol).trim().to_string();
        Self {
            recommended: false,
            ops_id: None,
            diagnostic: false,
            temporary: false,
            provider_id: target.provider_id,
            base_host: base_host(&base_url),
            base_url,
            api_key,
            model,
            share_id: target.share_id.clone(),
            protocol: assembly.agent.protocol.as_str().to_string(),
            agent_version: detected.map(|d| d.version.clone()).unwrap_or_default(),
            binary_sha256: detected
                .map(|d| d.binary_sha256.clone())
                .unwrap_or_default(),
        }
    }
}

struct InitialRows {
    run_id: i64,
    cell_result_id: i64,
}

pub(super) fn command_templates_from_agent(agent: &Agent, zen: bool) -> CommandTemplates {
    let mut templates = CommandTemplates {
        args: agent.args_template.clone(),
        continue_args: agent.continue_template.clone(),
        env: agent.env_template.clone(),
        files: agent.files_template.clone(),
    };
    // A diagnostic must finish on the first refusal. Codex otherwise waits
    // out a long Retry-After without emitting a terminal request ID. Only the
    // built-in preset has a known final TOML section for both turns.
    if zen && crate::seed::zen_preset_app(agent) == Some("codex") {
        templates.files.push_str("stream_max_retries = 0\n");
    }
    templates
}

pub(crate) async fn detect_agent_version(
    agent: &Agent,
    machine: Option<&Machine>,
) -> Result<DetectedVersion> {
    let args = render_args(&agent.version_args, &TemplateContext::default())
        .context("parse agent version_args")?;
    let args = if args.is_empty() {
        vec!["--version".to_string()]
    } else {
        args
    };
    if let Some(machine) = machine {
        crate::runner::ssh::detect_remote_version(machine, &agent.binary_path, &args).await
    } else {
        detect_version(Path::new(&agent.binary_path), &args).await
    }
}

/// Resolve the only documented target-base placeholder (`{{agent_key}}`).
/// Matrix availability performs the accept/reject decision; this function
/// produces the concrete URL used for execution.
fn resolve_agent_base_url(raw: &str, agent_key: &str) -> Result<String> {
    ensure!(!raw.trim().is_empty(), "target base URL is empty");
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let close = after_open
            .find("}}")
            .ok_or_else(|| anyhow!("unclosed placeholder in target base URL"))?;
        let name = after_open[..close].trim();
        ensure!(
            name == "agent_key",
            "unknown target base URL placeholder `{name}`"
        );
        ensure!(
            !agent_key.is_empty(),
            "target base URL requires an agent key, but this agent has none"
        );
        out.push_str(agent_key);
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    ensure!(
        !out.contains("{{") && !out.contains("}}"),
        "malformed target base URL"
    );
    let resolved = out.trim().trim_end_matches('/').to_string();
    ensure!(!resolved.is_empty(), "target base URL is empty");
    Ok(resolved)
}

fn base_host(base_url: &str) -> String {
    url::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default()
}

fn collect_configured_secrets(assembly: &CellAssembly) -> Vec<String> {
    let mut secrets = Vec::new();
    push_secret(&mut secrets, &assembly.environment.default_api_key);
    push_secret(&mut secrets, &assembly.environment.read_token);
    if let Some(target) = &assembly.target {
        push_secret(&mut secrets, &target.api_key);
        push_secret(
            &mut secrets,
            &target.effective_api_key(&assembly.environment),
        );
    }
    secrets
}

fn push_secret(secrets: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty() && !secrets.iter().any(|existing| existing == value) {
        secrets.push(value.to_string());
    }
}

fn collect_rendered_env_secrets(rendered: &RenderedCommand, secrets: &mut Vec<String>) {
    for (key, value) in &rendered.env {
        if is_sensitive_env_key(key) {
            push_secret(secrets, value);
        }
    }
}

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "AUTH", "CREDENTIAL"]
        .iter()
        .any(|marker| upper.contains(marker))
}

fn append_tool_secret_file(templates: &mut CommandTemplates, token: &str) {
    if !templates.files.is_empty() && !templates.files.ends_with('\n') {
        templates.files.push('\n');
    }
    templates.files.push_str("@@ ./validator-secret.txt\n");
    templates.files.push_str(token);
}

fn should_keep_sandbox(setting: &str, status: StepStatus) -> bool {
    match setting.trim().to_ascii_lowercase().as_str() {
        "all" => true,
        "none" => false,
        // `failed` is the documented default. Inconclusive outcomes are kept
        // as well because they are exactly the cases that need operator
        // diagnosis; cancelled and skipped runs have no diagnostic value.
        _ => matches!(status, StepStatus::Fail | StepStatus::Error),
    }
}

fn scenario_outcomes(run: &ScenarioRun) -> Vec<&RunOutcome> {
    let mut outcomes = vec![&run.turn1];
    if let Some(turn2) = &run.turn2 {
        outcomes.push(turn2);
    }
    outcomes
}

fn relative_display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

struct ScenarioSpec {
    first_prompt: String,
    second_prompt: Option<String>,
    expected: String,
}

impl ScenarioSpec {
    fn new(scenario: Scenario) -> Self {
        match scenario {
            Scenario::Basic => {
                let left = util::random_digits(6);
                let right = util::random_digits(6);
                let sum = left.parse::<u64>().unwrap_or(0) + right.parse::<u64>().unwrap_or(0);
                Self {
                    first_prompt: format!(
                        "Compute {left} + {right}. Reply with the result only, digits only."
                    ),
                    second_prompt: None,
                    expected: sum.to_string(),
                }
            }
            Scenario::Tool => {
                let token = format!("TSV-{}", util::random_hex(16));
                Self {
                    first_prompt: "Use your file reading tool to read ./validator-secret.txt and reply with its exact content only.".to_string(),
                    second_prompt: None,
                    expected: token,
                }
            }
            Scenario::MultiTurn => {
                let code = random_code_word();
                Self {
                    first_prompt: format!("Remember the code word {code}. Reply with OK only."),
                    second_prompt: Some(
                        "What is the code word I asked you to remember? Reply with the word only."
                            .to_string(),
                    ),
                    expected: code,
                }
            }
        }
    }
}

fn random_code_word() -> String {
    use rand::Rng;
    const WORDS: &[&str] = &[
        "OBSIDIAN", "CITRINE", "NEBULA", "QUARTZ", "EMBER", "HALCYON", "ZEPHYR",
    ];
    let mut rng = rand::thread_rng();
    let word = WORDS[rng.gen_range(0..WORDS.len())];
    format!("{}-{:02}", word, rng.gen_range(0..100))
}

#[derive(Clone, Debug)]
struct Judgement {
    status: StepStatus,
    reason_code: String,
    detail: String,
}

impl Judgement {
    fn new(status: StepStatus, reason_code: &str, detail: impl Into<String>) -> Self {
        Self {
            status,
            reason_code: reason_code.to_string(),
            detail: detail.into(),
        }
    }
}

fn judge_scenario_run(scenario: Scenario, run: &ScenarioRun, expected: &str) -> Judgement {
    if scenario == Scenario::MultiTurn {
        match run.turn2_disposition {
            Turn2Disposition::SkippedNoContinueTemplate => {
                return Judgement::new(
                    StepStatus::Skipped,
                    "skipped:no_continue_template",
                    "continue template is empty",
                );
            }
            Turn2Disposition::CancelledBeforeStart => {
                return Judgement::new(
                    StepStatus::Cancelled,
                    "cancelled",
                    "cancelled before the continuation turn started",
                );
            }
            Turn2Disposition::SkippedFirstTurnFailed => {
                let mut judgement = judge_outcome(scenario, &run.turn1, expected);
                // The first prompt contains the code word. It can never
                // prove resume succeeded, even when echoed before a timeout.
                if judgement.status == StepStatus::Pass {
                    judgement = Judgement::new(
                        StepStatus::Error,
                        if run.turn1.timed_out {
                            "timeout"
                        } else {
                            "agent_error"
                        },
                        "first turn did not finish",
                    );
                }
                judgement.detail = format!("turn 1 failed, turn 2 skipped. {}", judgement.detail);
                return judgement;
            }
            Turn2Disposition::Ran | Turn2Disposition::NotRequested => {}
        }
    }

    let outcome = decisive_outcome(scenario, run);
    judge_outcome(scenario, outcome, expected)
}

fn decisive_outcome(scenario: Scenario, run: &ScenarioRun) -> &RunOutcome {
    if scenario == Scenario::MultiTurn {
        if let Some(turn2) = &run.turn2 {
            return turn2;
        }
    }
    &run.turn1
}

/// Judge one invocation using the ordered table in PLAN §6.8. Since tap is M3,
/// HTTP evidence is explicitly marked as coming only from agent output.
fn judge_outcome(scenario: Scenario, outcome: &RunOutcome, expected: &str) -> Judgement {
    if let Some(error) = &outcome.spawn_error {
        return Judgement::new(
            StepStatus::Error,
            "spawn_failed",
            format!("unable to start agent: {error}"),
        );
    }
    if outcome.cancelled {
        return Judgement::new(StepStatus::Cancelled, "cancelled", "cancelled");
    }

    if let Some(failure) = &outcome.parsed.terminal_error {
        return judge_terminal_error(failure);
    }
    let answer = outcome.parsed.final_answer();
    let answer_matches = match scenario {
        Scenario::Basic => answer_contains_digits(&answer, expected),
        Scenario::Tool | Scenario::MultiTurn => answer_contains_token(&answer, expected),
    };
    if answer_matches {
        let nonzero =
            outcome.exit_code.map(|code| code != 0).unwrap_or(true) || outcome.signal.is_some();
        return if nonzero {
            Judgement::new(
                StepStatus::Pass,
                "ok_nonzero_exit",
                "expected answer was present but the process exit code was non-zero",
            )
        } else {
            Judgement::new(StepStatus::Pass, "ok", "")
        };
    }

    // Ignore successful tool output, echoed prompts and transient errors
    // from a completed turn when looking for fallback HTTP diagnostics.
    let stderr = outcome.stderr_text();
    let evidence = if outcome.parsed.has_terminal_event {
        String::new()
    } else {
        fallback_diagnostics(&outcome.stdout_text())
    };
    if let Some((reason, detail)) = classify_http_evidence(&evidence, &stderr) {
        let status = if reason.starts_with("http_") {
            StepStatus::Fail
        } else {
            StepStatus::Error
        };
        return Judgement::new(status, &reason, detail);
    }

    if outcome.timed_out {
        return Judgement::new(StepStatus::Error, "timeout", "invocation timed out");
    }

    if let Some(error) = &outcome.parsed.parse_error {
        return Judgement::new(
            StepStatus::Error,
            "parse_error",
            format!("output parse failed: {error}"),
        );
    }

    if !answer.is_empty() && outcome.exit_code == Some(0) {
        return Judgement::new(
            StepStatus::Fail,
            "answer_missing",
            "agent answered, but the answer did not contain the expected value",
        );
    }

    let detail = if let Some(error) = outcome.parsed.first_error() {
        format!("agent reported an error: {error}")
    } else if outcome.exit_code == Some(0) {
        "agent exited successfully without an assistant answer".to_string()
    } else {
        "agent exited without a usable answer".to_string()
    };
    Judgement::new(StepStatus::Error, "agent_error", detail)
}

/// Admin-only, read-only reinterpretation of an already redacted excerpt.
/// Missing terminal events never justify reclassifying a historical run.
#[cfg(test)]
pub(crate) fn preview_terminal(
    format: &str,
    stdout: &str,
    confirmed: Option<u16>,
) -> Option<String> {
    let error = super::parse::parse_output(format, stdout).terminal_error?;
    Some(preview_failure(error, confirmed))
}

pub(crate) fn preview_failure(
    mut error: super::parse::TerminalError,
    confirmed: Option<u16>,
) -> String {
    if error.http_status.is_none() {
        error.http_status = confirmed;
    }
    let result = judge_terminal_error(&error);
    format!(
        "{} · {} · {}",
        result.status.label(),
        result.reason_code,
        truncate_chars(&redact_text::<&str>(&result.detail, &[]), 500)
    )
}

fn judge_terminal_error(error: &super::parse::TerminalError) -> Judgement {
    let status = error.http_status.map(|n| format!("HTTP {n}"));
    let reason = classify_http_evidence(status.as_deref().unwrap_or(&error.message), "")
        .map(|(code, _)| code)
        .unwrap_or_else(|| "agent_error".into());
    let mut details = Vec::new();
    if let Some(id) = &error.request_id {
        details.push(format!("request_id={id}"));
    }
    if let Some(code) = &error.code {
        details.push(code.clone());
    }
    if let Some(param) = &error.param {
        details.push(format!("param={param}"));
    }
    if let Some(retryable) = error.retryable {
        details.push(format!("retryable={retryable}"));
    }
    let message = if details.is_empty() {
        error.message.clone()
    } else {
        format!("{} ({})", error.message, details.join(", "))
    };
    Judgement::new(
        if reason.starts_with("http_") {
            StepStatus::Fail
        } else {
            StepStatus::Error
        },
        &reason,
        message,
    )
}

/// Rate-limit detector for agent stdout/stderr. This is the orchestrator-local
/// fallback used until tap supplies authoritative HTTP evidence in M3.
pub fn detect_rate_limit(text: &str) -> bool {
    if detect_http_statuses(text).contains(&429) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("rate-limit")
        || lower.contains("too many requests")
}

fn fallback_diagnostics(stdout: &str) -> String {
    stdout
        .lines()
        .filter(
            |line| match serde_json::from_str::<serde_json::Value>(line) {
                Ok(value) if value.is_object() => {
                    matches!(
                        value["type"].as_str(),
                        Some("error" | "api_error" | "response.failed")
                    ) || (value.get("type").is_none() && value.get("error").is_some())
                }
                _ => true,
            },
        )
        .collect::<Vec<_>>()
        .join("\n")
}

fn classify_http_evidence(stdout: &str, stderr: &str) -> Option<(String, String)> {
    let mut combined = String::with_capacity(stdout.len() + stderr.len() + 1);
    combined.push_str(stdout);
    combined.push('\n');
    combined.push_str(stderr);
    let statuses = detect_http_statuses(&combined);
    if statuses.is_empty() {
        return detect_rate_limit(&combined).then(|| {
            (
                "rate_limited".to_owned(),
                "Agent reported a rate limit".to_owned(),
            )
        });
    }

    let evidence = |code: u16| format!("HTTP {code} observed in agent output (no tap evidence)");
    if statuses.iter().any(|code| matches!(*code, 401 | 403)) {
        let code = statuses
            .iter()
            .copied()
            .find(|code| matches!(code, 401 | 403))
            .unwrap();
        return Some(("auth".to_string(), evidence(code)));
    }
    if statuses.contains(&402) {
        return Some(("billing".to_string(), evidence(402)));
    }
    if statuses.contains(&408) {
        return Some(("timeout".to_string(), evidence(408)));
    }
    if statuses.contains(&429) {
        if combined.contains("OpenCode Zen upstream request_gate")
            && combined.contains("category=free_lane_gate")
        {
            return Some((
                "rate_limited".to_string(),
                "OpenCode Zen 免费通道拒绝本次请求（HTTP 429，free_lane_gate）。请遵守上游使用条件和重试时间。".into(),
            ));
        }
        return Some(("rate_limited".to_string(), evidence(429)));
    }
    if let Some(code) = statuses
        .iter()
        .copied()
        .find(|code| matches!(*code, 502..=504) || (520..530).contains(code))
    {
        return Some(("upstream_unavailable".to_string(), evidence(code)));
    }
    if let Some(code) = statuses
        .iter()
        .copied()
        .find(|code| matches!(*code, 400 | 404 | 405 | 413 | 415 | 422))
    {
        return Some((format!("http_{code}"), evidence(code)));
    }
    if statuses.contains(&500) {
        return Some(("http_500".to_string(), evidence(500)));
    }
    None
}

fn detect_http_statuses(text: &str) -> Vec<u16> {
    let mut out = Vec::new();

    // Structured JSON evidence first. This catches `statusCode: 429` even when
    // the human-readable error text no longer carries the number.
    for value in json_values(text) {
        collect_json_status_codes(&value, &mut out, 0);
    }

    // Textual fallback for common CLI renderings: "HTTP 429", "status: 429",
    // "statusCode=429", and JSON snippets that were not complete JSON lines.
    let regex = regex::Regex::new(r#"(?ix)\b(?:http(?:/\d(?:\.\d)?)?|api\s+error:)\s+([1-5][0-9]{2})\b|\b(?:status|status[_-]?code|statuscode|code)\b[\"']?\s*[:=]\s*[\"']?([1-5][0-9]{2})[\"']?"#).expect("HTTP status regex compiles");
    for captures in regex.captures_iter(text) {
        for index in 1..=2 {
            if let Some(matched) = captures.get(index) {
                if let Ok(code) = matched.as_str().parse::<u16>() {
                    push_status(&mut out, code);
                }
            }
        }
    }
    out
}

fn json_values(text: &str) -> Vec<serde_json::Value> {
    let mut values = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str(line) {
            values.push(value);
        }
    }
    if values.is_empty() {
        if let Ok(value) = serde_json::from_str(text) {
            values.push(value);
        }
    }
    values
}

fn collect_json_status_codes(value: &serde_json::Value, out: &mut Vec<u16>, depth: usize) {
    if depth > 8 {
        return;
    }
    match value {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                let normalized = key.to_ascii_lowercase();
                if matches!(
                    normalized.as_str(),
                    "status"
                        | "statuscode"
                        | "status_code"
                        | "code"
                        | "http_status"
                        | "httpstatus"
                        | "api_error_status"
                ) {
                    let code = value
                        .as_u64()
                        .and_then(|n| u16::try_from(n).ok())
                        .or_else(|| value.as_str().and_then(|s| s.parse::<u16>().ok()));
                    if let Some(code) = code {
                        push_status(out, code);
                    }
                }
                collect_json_status_codes(value, out, depth + 1);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_status_codes(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn push_status(out: &mut Vec<u16>, code: u16) {
    if (100..=599).contains(&code) && !out.contains(&code) {
        out.push(code);
    }
}

#[derive(Clone, Debug)]
struct ScenarioEvidence {
    scenario: Scenario,
    status: StepStatus,
    reason_code: String,
    detail: String,
    attempts: i64,
    process_count: i64,
    warning_count: i64,
    metadata_warning_count: i64,
    terminal_request_id: String,
    finished_at: i64,
    exit_code: Option<i32>,
    duration_ms: Option<i64>,
    command: String,
    expected: String,
    assistant_text: String,
    tool_calls: Option<i64>,
    stdout_excerpt: String,
    stderr_excerpt: String,
    artifact_path: String,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
}

impl ScenarioEvidence {
    fn report(&self) -> ScenarioReport {
        ScenarioReport {
            scenario: self.scenario,
            status: self.status,
            reason_code: self.reason_code.clone(),
            attempts: self.attempts,
            duration_ms: self.duration_ms,
            expected: self.expected.clone(),
            artifact_path: self.artifact_path.clone(),
        }
    }

    fn error_before_start(scenario: Scenario, reason_code: &str, detail: String) -> Self {
        Self::not_started(
            scenario,
            StepStatus::Error,
            reason_code,
            detail,
            String::new(),
        )
    }

    fn cancelled_before_start(scenario: Scenario) -> Self {
        Self::not_started(
            scenario,
            StepStatus::Cancelled,
            "cancelled",
            "cancelled before the scenario started".to_string(),
            String::new(),
        )
    }

    fn skipped_no_continue(scenario: Scenario, expected: String) -> Self {
        Self::not_started(
            scenario,
            StepStatus::Skipped,
            "skipped:no_continue_template",
            "continue template is empty".to_string(),
            expected,
        )
    }

    fn not_started(
        scenario: Scenario,
        status: StepStatus,
        reason_code: &str,
        detail: String,
        expected: String,
    ) -> Self {
        Self {
            scenario,
            status,
            reason_code: reason_code.to_string(),
            detail,
            attempts: 0,
            process_count: 0,
            warning_count: 0,
            metadata_warning_count: 0,
            terminal_request_id: String::new(),
            finished_at: util::now_millis(),
            exit_code: None,
            duration_ms: None,
            command: String::new(),
            expected,
            assistant_text: String::new(),
            tool_calls: None,
            stdout_excerpt: String::new(),
            stderr_excerpt: String::new(),
            artifact_path: String::new(),
            input_tokens: None,
            output_tokens: None,
        }
    }

    fn from_execution(
        scenario: Scenario,
        expected: String,
        run: &ScenarioRun,
        judgement: Judgement,
        binary_path: &Path,
        artifact_paths: &std::collections::HashMap<u32, String>,
        secrets: &[String],
    ) -> Self {
        let outcome = decisive_outcome(scenario, run);
        let mut argv = Vec::with_capacity(outcome.argv.len() + 1);
        argv.push(binary_path.to_string_lossy().into_owned());
        argv.extend(outcome.argv.iter().cloned());
        let command = safe_command_display(&argv, secrets);
        let stdout_text = outcome.stdout_text();
        let stderr_text = outcome.stderr_text();
        let stdout_excerpt = head_tail_excerpt(&redact_text(&stdout_text, secrets), 32);
        let stderr_excerpt = head_tail_excerpt(&redact_text(&stderr_text, secrets), 32);
        let assistant_text =
            head_tail_excerpt(&redact_text(&outcome.parsed.assistant_text, secrets), 32);
        let detail = truncate_chars(&redact_text(&judgement.detail, secrets), 500);
        let (input_tokens, output_tokens) = usage_for_run(run);
        Self {
            scenario,
            status: judgement.status,
            reason_code: judgement.reason_code,
            detail,
            attempts: 1,
            process_count: scenario_outcomes(run)
                .into_iter()
                .filter(|o| o.spawn_error.is_none())
                .count() as i64,
            warning_count: scenario_outcomes(run)
                .into_iter()
                .map(|o| o.parsed.warnings.len() as i64)
                .sum(),
            metadata_warning_count: scenario_outcomes(run)
                .into_iter()
                .flat_map(|o| &o.parsed.warnings)
                .filter(|message| {
                    message.starts_with("Model metadata") && message.contains("not found")
                })
                .count() as i64,
            terminal_request_id: outcome
                .parsed
                .terminal_error
                .as_ref()
                .and_then(|e| e.request_id.as_deref())
                .filter(|id| redact_text(id, secrets) == *id)
                .unwrap_or_default()
                .to_owned(),
            finished_at: util::now_millis(),
            exit_code: outcome.exit_code,
            duration_ms: Some(run.duration_ms.min(i64::MAX as u64) as i64),
            command,
            expected,
            assistant_text,
            tool_calls: Some(outcome.parsed.tool_calls.min(i64::MAX as u64) as i64),
            stdout_excerpt,
            stderr_excerpt,
            artifact_path: artifact_paths
                .get(&outcome.turn)
                .cloned()
                .unwrap_or_default(),
            input_tokens,
            output_tokens,
        }
    }
}

fn usage_for_run(run: &ScenarioRun) -> (Option<i64>, Option<i64>) {
    let mut input: Option<u64> = None;
    let mut output: Option<u64> = None;
    for outcome in scenario_outcomes(run) {
        if let Some(usage) = outcome.usage {
            if let Some(value) = usage.input_tokens {
                input = Some(input.unwrap_or(0).saturating_add(value));
            }
            if let Some(value) = usage.output_tokens {
                output = Some(output.unwrap_or(0).saturating_add(value));
            }
        }
    }
    (
        input.map(|v| v.min(i64::MAX as u64) as i64),
        output.map(|v| v.min(i64::MAX as u64) as i64),
    )
}

fn sum_usage(evidence: &[ScenarioEvidence]) -> (Option<i64>, Option<i64>) {
    let input = evidence
        .iter()
        .filter_map(|item| item.input_tokens)
        .fold(None::<i64>, |acc, value| {
            Some(acc.unwrap_or(0).saturating_add(value))
        });
    let output = evidence
        .iter()
        .filter_map(|item| item.output_tokens)
        .fold(None::<i64>, |acc, value| {
            Some(acc.unwrap_or(0).saturating_add(value))
        });
    (input, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::models::Protocol;
    use crate::seed;
    use rusqlite::params;
    use std::fs;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    const ENV_SECRET: &str = "env-default-secret-abcdef";
    const TARGET_SECRET: &str = "target-secret-1234567890";

    struct Fixture {
        db: Arc<Db>,
        data_dir: PathBuf,
        _temp: tempfile::TempDir,
        environment_id: i64,
        agent_id: i64,
        provider_id: i64,
    }

    #[cfg(unix)]
    impl Fixture {
        fn new(mode: &str) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let data_dir = temp.path().join("data");
            let script = temp.path().join("fake-claude");
            write_fake_cli(&script);
            let db = Arc::new(Db::open_memory().unwrap());
            let now = util::now_millis();
            let script_text = script.to_string_lossy().into_owned();
            let env_template = format!("ANTHROPIC_AUTH_TOKEN={{{{api_key}}}}\nFAKE_MODE={mode}\n");
            let (environment_id, agent_id, provider_id) = db
                .with(|conn| {
                    assert!(seed::seed_if_empty(conn, now)?);
                    conn.execute(
                        "UPDATE agents SET
                           binary_path = ?1, version_args = '--version',
                           args_template = ?2, continue_template = ?3,
                           env_template = ?4, files_template = '', timeout_secs = 8,
                           use_tap = 0, enabled = 1
                         WHERE key = 'claude-code'",
                        params![
                            script_text,
                            "-p {{prompt}}\n--output-format stream-json\n",
                            "--continue\n-p {{prompt}}\n--output-format stream-json\n",
                            env_template,
                        ],
                    )?;
                    let agent_id: i64 = conn.query_row(
                        "SELECT id FROM agents WHERE key = 'claude-code'",
                        [],
                        |row| row.get(0),
                    )?;
                    let provider_id: i64 = conn.query_row(
                        "SELECT id FROM providers WHERE key = 'devin'",
                        [],
                        |row| row.get(0),
                    )?;
                    let environment = Environment {
                        id: 0,
                        slug: "test".to_string(),
                        name: "Test".to_string(),
                        router_url: "https://router.example".to_string(),
                        admin_email: "".to_string(),
                        default_base_url: "https://env-default.example".to_string(),
                        default_api_key: ENV_SECRET.to_string(),
                        read_token: String::new(),
                        allow_inference: true,
                        public: true,
                        public_title: String::new(),
                        public_title_en: String::new(),
                        revision: 0,
                        notes: String::new(),
                        sort_order: 0,
                    };
                    let environment_id = store::insert_environment(conn, &environment, now)?;
                    let target = Target {
                        id: 0,
                        provider_id,
                        environment_id,
                        base_url: "https://share.example".to_string(),
                        api_key: TARGET_SECRET.to_string(),
                        share_id: "share-test".to_string(),
                        protocols: vec![Protocol::Messages],
                        model_messages: "fake-model".to_string(),
                        model_responses: String::new(),
                        model_chat: String::new(),
                        model_generate_content: String::new(),
                        min_interval_secs: 0,
                        last_check_status: String::new(),
                        last_check_at: None,
                        notes: String::new(),
                        updated_at: 0,
                    };
                    store::insert_target(conn, &target, now)?;
                    Ok::<_, anyhow::Error>((environment_id, agent_id, provider_id))
                })
                .unwrap();
            Self {
                db,
                data_dir,
                _temp: temp,
                environment_id,
                agent_id,
                provider_id,
            }
        }

        fn revision(&self) -> i64 {
            self.db
                .with(|conn| {
                    Ok(conn.query_row(
                        "SELECT revision FROM environments WHERE id = ?1",
                        [self.environment_id],
                        |row| row.get(0),
                    )?)
                })
                .unwrap()
        }

        fn orchestrator(&self) -> Orchestrator {
            Orchestrator::new(
                Arc::clone(&self.db),
                self.data_dir.clone(),
                OrchestratorConfig {
                    max_concurrent: 1,
                    ..OrchestratorConfig::default()
                },
            )
        }
    }

    #[cfg(unix)]
    fn write_fake_cli(path: &Path) {
        let script = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  printf '%s\n' 'fake-claude 1.2.3'
  exit 0
fi

prompt=""
take_prompt=0
for arg in "$@"; do
  if [ "$take_prompt" = "1" ]; then
    prompt="$arg"
    take_prompt=0
  fi
  if [ "$arg" = "-p" ]; then
    take_prompt=1
  fi
done

printf 'diagnostic target=%s env=__ENV_SECRET__\n' "$ANTHROPIC_AUTH_TOKEN" >&2

emit_answer() {
  answer="$1"
  tool="$2"
  printf '%s\n' '{"type":"system","subtype":"init","model":"fake-model","session_id":"fake-session"}'
  if [ "$tool" = "1" ]; then
    printf '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"./validator-secret.txt"}},{"type":"text","text":"%s"}]}}\n' "$answer"
    printf '{"type":"user","message":{"content":[{"type":"tool_result","content":"%s"}]}}\n' "$answer"
  else
    printf '{"type":"assistant","message":{"content":[{"type":"text","text":"%s"}]}}\n' "$answer"
  fi
  printf '{"type":"result","is_error":false,"result":"%s","usage":{"input_tokens":11,"output_tokens":3},"num_turns":1}\n' "$answer"
}

if [ "$FAKE_MODE" = "sleep" ]; then
  sleep 30
  exit 0
fi

if [ "$FAKE_MODE" = "terminal" ]; then
  printf '%s\n' '{"type":"assistant","error":"invalid_request","message":{"content":[{"type":"text","text":"API Error: 400"}]}}'
  printf '%s\n' '{"type":"result","subtype":"success","is_error":true,"api_error_status":400,"result":"API Error: 400 Claude adaptive thinking"}'
  exit 1
fi

if [ "$FAKE_MODE" = "rate" ]; then
  printf '%s\n' '{"type":"error","error":{"message":"Rate limit exceeded","statusCode":429}}'
  printf '%s\n' 'HTTP 429 too many requests' >&2
  exit 1
fi

if [ "$FAKE_MODE" = "fail" ]; then
  emit_answer WRONG 0
  exit 0
fi

answer=""
tool=0
case "$prompt" in
  Compute\ *\ +\ *)
    pair=$(printf '%s\n' "$prompt" | sed -n 's/^Compute \([0-9][0-9]*\) + \([0-9][0-9]*\)\..*/\1 \2/p')
    set -- $pair
    if [ "$#" -eq 2 ]; then
      answer=$(( $1 + $2 ))
    fi
    ;;
  Use\ your\ file\ reading\ tool*)
    answer=$(cat ./validator-secret.txt 2>/dev/null)
    tool=1
    ;;
  Remember\ the\ code\ word\ *)
    code=$(printf '%s\n' "$prompt" | sed -n 's/^Remember the code word \([A-Z0-9-]*\)\..*/\1/p')
    printf '%s' "$code" > "$HOME/.fake-agent-memory"
    answer="OK"
    ;;
  *code\ word*)
    answer=$(cat "$HOME/.fake-agent-memory" 2>/dev/null)
    ;;
  *)
    answer="OK"
    ;;
esac

emit_answer "$answer" "$tool"
exit 0
"#;
        let script = script.replace("__ENV_SECRET__", ENV_SECRET);
        fs::write(path, script).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_cell_end_to_end_pass_persists_redacted_evidence() {
        let fixture = Fixture::new("pass");
        let revision_before = fixture.revision();
        let orchestrator = fixture.orchestrator();

        let report = orchestrator
            .run_cell(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                Scenario::ALL.to_vec(),
            )
            .await
            .unwrap();

        assert_eq!(report.conclusion, CellStatus::Pass);
        assert!(report.error.is_none(), "report error: {:?}", report.error);
        assert_eq!(report.scenarios.len(), 3);
        assert!(report
            .scenarios
            .iter()
            .all(|scenario| scenario.status == StepStatus::Pass));
        assert!(report
            .scenarios
            .iter()
            .all(|scenario| !scenario.artifact_path.is_empty()));
        assert!(fixture.revision() > revision_before);
        assert!(!fixture
            .data_dir
            .join("sandboxes")
            .join(report.run_id.to_string())
            .read_dir()
            .unwrap()
            .any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("basic-")));

        #[derive(Debug)]
        struct Row {
            status: String,
            reason: String,
            command: String,
            stdout: String,
            stderr: String,
            artifact_path: String,
            tool_calls: Option<i64>,
        }

        let (run_status, run_completed, cell_status, summary, version, input_tokens, rows, audits) =
            fixture
                .db
                .with({
                    let run_id = report.run_id;
                    let cell_result_id = report.cell_result_id;
                    move |conn| {
                        let (run_status, run_completed): (String, i64) = conn.query_row(
                            "SELECT status, completed FROM runs WHERE id = ?1",
                            [run_id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )?;
                        let (cell_status, summary, version, input_tokens): (
                            String,
                            String,
                            String,
                            Option<i64>,
                        ) = conn.query_row(
                            "SELECT status, summary, agent_version, input_tokens FROM cell_results WHERE id = ?1",
                            [cell_result_id],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                        )?;
                        let mut stmt = conn.prepare(
                            "SELECT status, reason_code, command, stdout_excerpt, stderr_excerpt, artifact_path, tool_calls
                             FROM scenario_results WHERE cell_result_id = ?1 ORDER BY id",
                        )?;
                        let rows = stmt
                            .query_map([cell_result_id], |row| {
                                Ok(Row {
                                    status: row.get(0)?,
                                    reason: row.get(1)?,
                                    command: row.get(2)?,
                                    stdout: row.get(3)?,
                                    stderr: row.get(4)?,
                                    artifact_path: row.get(5)?,
                                    tool_calls: row.get(6)?,
                                })
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        let audits: i64 = conn.query_row(
                            "SELECT COUNT(*) FROM audit_log WHERE action IN ('run_started', 'run_finished')",
                            [],
                            |row| row.get(0),
                        )?;
                        Ok::<_, anyhow::Error>((
                            run_status,
                            run_completed,
                            cell_status,
                            summary,
                            version,
                            input_tokens,
                            rows,
                            audits,
                        ))
                    }
                })
                .unwrap();

        assert_eq!(run_status, "done");
        assert_eq!(run_completed, 1);
        assert_eq!(cell_status, "pass");
        assert_eq!(summary, "");
        assert_eq!(version, "1.2.3");
        assert!(input_tokens.unwrap_or(0) >= 33);
        assert_eq!(rows.len(), 3);
        assert!(audits >= 2);
        assert!(rows.iter().all(|row| row.status == "pass"));
        assert!(rows.iter().all(|row| row.reason == "ok"));
        assert!(rows.iter().any(|row| row.tool_calls.unwrap_or(0) > 0));

        let public_dir = fixture
            .data_dir
            .join("artifacts")
            .join("public")
            .join(report.run_id.to_string());
        assert!(public_dir.is_dir(), "public artifact dir missing");
        let mut public_text = String::new();
        let mut file_count = 0;
        for entry in fs::read_dir(&public_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                file_count += 1;
                public_text.push_str(&fs::read_to_string(&path).unwrap());
                public_text.push('\n');
            }
        }
        assert!(file_count >= 9, "expected command/stdout/stderr artifacts");
        assert!(!public_text.contains(TARGET_SECRET));
        assert!(!public_text.contains(ENV_SECRET));
        assert!(public_text.contains("***"));
        assert!(rows.iter().all(|row| {
            !row.command.contains(TARGET_SECRET)
                && !row.stdout.contains(TARGET_SECRET)
                && !row.stderr.contains(TARGET_SECRET)
                && !row.command.contains(ENV_SECRET)
                && !row.stdout.contains(ENV_SECRET)
                && !row.stderr.contains(ENV_SECRET)
        }));
        for row in &rows {
            assert!(
                fixture.data_dir.join(&row.artifact_path).is_file(),
                "artifact path {} does not exist",
                row.artifact_path
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_400_stops_before_resume_and_modes_do_not_merge() {
        let fixture = Fixture::new("terminal");
        let runner = fixture.orchestrator();
        let report = runner
            .run_cell(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                vec![Scenario::MultiTurn],
            )
            .await
            .unwrap();
        assert_eq!(report.scenarios[0].reason_code, "http_400");
        assert_eq!(report.scenarios[0].status, StepStatus::Fail);
        let mut job = CellRunRequest::new(
            fixture.environment_id,
            fixture.agent_id,
            fixture.provider_id,
            vec![Scenario::Basic],
        );
        job.recommended = true;
        runner.enqueue_job(job).unwrap();
        let unavailable = runner.run_next().await.unwrap().unwrap();
        assert_eq!(unavailable.scenarios[0].reason_code, "zen_preflight");
        fixture
            .db
            .with(|conn| {
                let primary = &store::latest_cell_results(conn, fixture.environment_id)?[0];
                assert_eq!(primary.run_id, report.run_id);
                let second = store::cell_result_in_mode(
                    conn,
                    fixture.environment_id,
                    fixture.agent_id,
                    fixture.provider_id,
                    "recommended",
                    None,
                )?
                .unwrap();
                assert_eq!(second.run_id, unavailable.run_id);
                let (count, detail): (i64, String) = conn.query_row(
                    "SELECT process_count,detail FROM scenario_results WHERE cell_result_id=?1",
                    [primary.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                assert_eq!(count, 1);
                assert!(detail.contains("turn 2 skipped") && detail.contains("adaptive thinking"));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn fallback_status_never_comes_from_a_tool_result_or_user_prompt() {
        let stdout = r#"{"type":"user","content":"API Error: 400"}
{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"HTTP 429"}}
{"type":"assistant","message":{"content":"HTTP 401"}}"#;
        assert!(classify_http_evidence(&fallback_diagnostics(stdout), "").is_none());
        let diag = fallback_diagnostics(r#"{"type":"error","error":{"statusCode":503}}"#);
        assert_eq!(
            classify_http_evidence(&diag, "").unwrap().0,
            "upstream_unavailable"
        );
    }

    #[test]
    fn cli_preview_prefers_nested_failure_and_requires_http_evidence() {
        let wrapped = r#"{"type":"turn.failed","error":{"message":"unexpected status 502 Bad Gateway: upstream body"}}"#;
        assert!(preview_terminal("codex_jsonl", wrapped, None)
            .unwrap()
            .contains("upstream_unavailable"));
        let gate = classify_http_evidence(
            "OpenCode Zen upstream request_gate: HTTP 429; category=free_lane_gate",
            "",
        )
        .unwrap();
        assert_eq!(gate.0, "rate_limited");
        assert!(gate.1.contains("free_lane_gate"));
        let mut failure = serde_json::json!({"error":{"message":"hosted web_search","code":"tokenswitch_invalid_request","param":"tools","details":{"retryable":false}}});
        failure["padding"] = serde_json::json!("x".repeat(800));
        failure["request_id"] = serde_json::json!("test-40");
        let warning = r#"{"type":"item.completed","item":{"type":"error","message":"Model metadata not found"}}"#;
        let stdout = format!(
            "{warning}\n{}",
            serde_json::json!({"type":"turn.failed","error":{"message":failure.to_string()}})
        );
        let parsed = super::super::parse::parse_codex_jsonl(&stdout);
        assert_eq!(parsed.first_error(), Some("hosted web_search"));
        assert_eq!(parsed.warnings.len(), 1);
        let err = parsed.terminal_error.unwrap();
        assert_eq!(err.request_id.as_deref(), Some("test-40"));
        assert_eq!(err.retryable, Some(false));
        assert_eq!(err.param.as_deref(), Some("tools"));
        assert_eq!(err.code.as_deref(), Some("tokenswitch_invalid_request"));
        assert!(preview_terminal("codex_jsonl", &stdout, None)
            .unwrap()
            .contains("agent_error"));
        assert!(preview_terminal("codex_jsonl", &stdout, Some(400))
            .unwrap()
            .contains("http_400"));
        let failure = r#"{"type":"result","is_error":true,"result":"API Error: 400 invalid rate limit setting"}"#;
        assert!(preview_terminal("claude_stream_json", failure, None)
            .unwrap()
            .contains("http_400"));
        let ok = format!(
            "{warning}\n{}\n{}\n{}",
            r#"{"type":"error","message":"HTTP 503 reconnecting"}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"success"}}"#,
            r#"{"type":"turn.completed"}"#
        );
        assert_eq!(
            super::super::parse::parse_codex_jsonl(&ok).final_answer(),
            "success"
        );
        assert!(preview_terminal("codex_jsonl", &ok, Some(503)).is_none());
        for (status, reason) in [
            (400, "http_400"),
            (401, "auth"),
            (402, "billing"),
            (408, "timeout"),
            (429, "rate_limited"),
            (503, "upstream_unavailable"),
        ] {
            let json = serde_json::json!({"type":"result","is_error":true,"subtype":"success","result":format!("API Error: {status} rejected")});
            assert!(
                preview_terminal("claude_stream_json", &json.to_string(), None)
                    .unwrap()
                    .contains(reason)
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wrong_answer_is_a_compatibility_failure() {
        let fixture = Fixture::new("fail");
        let report = fixture
            .orchestrator()
            .run_cell(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                vec![Scenario::Basic],
            )
            .await
            .unwrap();
        assert_eq!(report.conclusion, CellStatus::Fail);
        assert_eq!(report.scenarios[0].status, StepStatus::Fail);
        assert_eq!(report.scenarios[0].reason_code, "answer_missing");
        assert!(fixture
            .data_dir
            .join("sandboxes")
            .join(report.run_id.to_string())
            .read_dir()
            .unwrap()
            .any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("basic-")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn zen_rate_limit_stops_new_scenarios_without_counting_skips_as_requests() {
        let fixture = Fixture::new("rate");
        fixture
            .db
            .with(|conn| {
                conn.execute(
                    "UPDATE providers SET provider_type='opencode_zen' WHERE key='devin'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let report = fixture
            .orchestrator()
            .run_cell(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                vec![Scenario::Basic, Scenario::Tool, Scenario::MultiTurn],
            )
            .await
            .unwrap();
        assert_eq!(report.scenarios[0].reason_code, "rate_limited");
        assert_eq!(report.scenarios.len(), 3);
        for s in &report.scenarios[1..] {
            assert_eq!(s.status, StepStatus::Skipped);
            assert_eq!(s.reason_code, "skipped:zen_rate_limit");
            assert_eq!(s.attempts, 0);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rate_limit_is_inconclusive_not_a_failure() {
        let fixture = Fixture::new("rate");
        let report = fixture
            .orchestrator()
            .run_cell(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                vec![Scenario::Basic],
            )
            .await
            .unwrap();
        assert_eq!(report.conclusion, CellStatus::Error);
        assert_eq!(report.scenarios[0].status, StepStatus::Error);
        assert_eq!(report.scenarios[0].reason_code, "rate_limited");
        assert_ne!(report.conclusion, CellStatus::Fail);

        let (cell_status, summary): (String, String) = fixture
            .db
            .with(move |conn| {
                Ok(conn.query_row(
                    "SELECT status, summary FROM cell_results WHERE id = ?1",
                    [report.cell_result_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(cell_status, "error");
        assert!(summary.contains("HTTP 429"), "summary: {summary}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_reaches_the_executor_and_is_persisted() {
        let fixture = Fixture::new("sleep");
        let orchestrator = fixture.orchestrator();
        let token = CancellationToken::new();
        let runner = orchestrator.clone();
        let cancel = token.clone();
        let handle = tokio::spawn(async move {
            runner
                .run_cell_with_cancellation(
                    fixture.environment_id,
                    fixture.agent_id,
                    fixture.provider_id,
                    vec![Scenario::Basic],
                    cancel,
                )
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        token.cancel();
        let report = tokio::time::timeout(Duration::from_secs(6), handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.conclusion, CellStatus::Cancelled);
        assert_eq!(report.scenarios[0].status, StepStatus::Cancelled);
        assert_eq!(report.scenarios[0].reason_code, "cancelled");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_detection_failure_is_persisted_as_an_error_result() {
        let fixture = Fixture::new("pass");
        fixture
            .db
            .with(move |conn| {
                conn.execute(
                    "UPDATE agents SET binary_path = '/definitely/missing/fake-claude' WHERE key = 'claude-code'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        let report = fixture
            .orchestrator()
            .run_cell(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                vec![Scenario::Basic],
            )
            .await
            .unwrap();

        assert_eq!(report.conclusion, CellStatus::Error);
        assert!(report.error.is_some());
        assert_eq!(report.scenarios[0].status, StepStatus::Error);
        assert_eq!(report.scenarios[0].reason_code, "spawn_failed");
        assert_eq!(report.scenarios[0].attempts, 0);
        let cell_status: String = fixture
            .db
            .with(move |conn| {
                Ok(conn.query_row(
                    "SELECT status FROM cell_results WHERE id = ?1",
                    [report.cell_result_id],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(cell_status, "error");
    }

    #[test]
    fn duplicate_cell_guard_conflict_is_typed_and_released() {
        let db = Arc::new(Db::open_memory().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let orchestrator = Orchestrator::new(db, temp.path().join("data"), 1);
        let key = CellKey {
            environment_id: 1,
            agent_id: 2,
            provider_id: 3,
        };
        let guard = orchestrator.try_enter_cell(key).unwrap();
        let conflict = match orchestrator.try_enter_cell(key) {
            Ok(_) => panic!("duplicate cell guard unexpectedly acquired"),
            Err(error) => error,
        };
        assert!(conflict.downcast_ref::<CellAlreadyRunning>().is_some());
        drop(guard);
        assert!(orchestrator.try_enter_cell(key).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn queued_target_change_and_duplicate_are_rejected() {
        let fixture = Fixture::new("pass");
        let runner = fixture.orchestrator();
        let job = CellRunRequest::new(
            fixture.environment_id,
            fixture.agent_id,
            fixture.provider_id,
            vec![Scenario::Basic],
        );
        runner.enqueue_job(job.clone()).unwrap();
        assert!(runner.enqueue_job(job).is_err());
        fixture
            .db
            .with(|c| {
                c.execute("UPDATE targets SET share_id='replacement'", [])?;
                Ok(())
            })
            .unwrap();
        assert!(runner
            .run_next()
            .await
            .unwrap_err()
            .to_string()
            .contains("变更"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn queue_run_next_executes_one_job() {
        let fixture = Fixture::new("pass");
        let orchestrator = fixture.orchestrator();
        orchestrator
            .enqueue(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                vec![Scenario::Basic],
            )
            .unwrap();
        assert_eq!(orchestrator.queue_len().unwrap(), 1);
        let report = orchestrator.run_next().await.unwrap().unwrap();
        assert_eq!(report.conclusion, CellStatus::Pass);
        assert_eq!(orchestrator.queue_len().unwrap(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_cell_removes_a_queued_job_before_it_starts() {
        let fixture = Fixture::new("pass");
        let orchestrator = fixture.orchestrator();
        orchestrator
            .enqueue(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                vec![Scenario::Basic],
            )
            .unwrap();
        let outcome = orchestrator
            .cancel_cell(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
            )
            .unwrap();
        assert_eq!(outcome, CellCancelOutcome::QueuedRemoved(1));
        assert_eq!(orchestrator.queue_len().unwrap(), 0);
        assert!(orchestrator.run_next().await.unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn enqueue_emits_a_matrix_refresh_event() {
        let fixture = Fixture::new("pass");
        let (tx, mut rx) = tokio::sync::broadcast::channel(4);
        let orchestrator = Orchestrator::new(
            Arc::clone(&fixture.db),
            fixture.data_dir.clone(),
            OrchestratorConfig {
                events: Some(tx),
                ..OrchestratorConfig::default()
            },
        );
        orchestrator
            .enqueue(
                fixture.environment_id,
                fixture.agent_id,
                fixture.provider_id,
                vec![Scenario::Basic],
            )
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(payload["type"], "run_queued");
        assert_eq!(payload["environment_id"], fixture.environment_id);
        assert_eq!(payload["agent_id"], fixture.agent_id);
        assert_eq!(payload["provider_id"], fixture.provider_id);
    }

    #[test]
    fn rate_limit_detection_covers_numeric_and_textual_signals() {
        assert!(detect_rate_limit(r#"{"error":{"statusCode":429}}"#));
        assert!(detect_rate_limit("HTTP/1.1 429 Too Many Requests"));
        assert!(detect_rate_limit("Rate limit exceeded"));
        assert!(!detect_rate_limit("ordinary output"));
    }
}
