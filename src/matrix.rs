//! Pure matrix snapshot logic.
//!
//! This module deliberately has no database or network access. Callers load the
//! domain rows once and pass them here; the same snapshot can then feed the
//! admin table, SVG renderer, public page and JSON endpoint.

use crate::models::{
    Agent, CellResult, CellStatus, Environment, Protocol, Provider, ReconcileStatus, Scenario,
    ScenarioResult, Settings, StepStatus, Target,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

pub const PUBLIC_MATRIX_SCHEMA: &str = "tokenswitch-validator/matrix@1";
const MILLIS_PER_DAY: i64 = 24 * 60 * 60 * 1000;

/// Whether the current configuration allows one `(agent, provider)` cell to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellAvailability {
    Runnable,
    /// No target exists for the provider in this environment, or its endpoint
    /// or key cannot be resolved even after applying environment defaults.
    NotConfigured,
    /// The target exists, but this agent/protocol combination cannot use it.
    NotApplicable,
}

impl CellAvailability {
    pub fn is_runnable(self) -> bool {
        matches!(self, CellAvailability::Runnable)
    }
}

/// Display status of a matrix cell. The first three variants are presentation
/// states; the rest are the public names of `CellStatus` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatrixCellStatus {
    NotConfigured,
    NotApplicable,
    NotRun,
    Queued,
    Running,
    Pass,
    Partial,
    Fail,
    Inconclusive,
    Cancelled,
}

impl MatrixCellStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            MatrixCellStatus::NotConfigured => "not_configured",
            MatrixCellStatus::NotApplicable => "not_applicable",
            MatrixCellStatus::NotRun => "not_run",
            MatrixCellStatus::Queued => "queued",
            MatrixCellStatus::Running => "running",
            MatrixCellStatus::Pass => "pass",
            MatrixCellStatus::Partial => "partial",
            MatrixCellStatus::Fail => "fail",
            MatrixCellStatus::Inconclusive => "inconclusive",
            MatrixCellStatus::Cancelled => "cancelled",
        }
    }

    pub fn from_cell_status(status: CellStatus) -> Self {
        match status {
            CellStatus::Queued => MatrixCellStatus::Queued,
            CellStatus::Running => MatrixCellStatus::Running,
            CellStatus::Pass => MatrixCellStatus::Pass,
            CellStatus::Partial => MatrixCellStatus::Partial,
            CellStatus::Fail => MatrixCellStatus::Fail,
            CellStatus::Error => MatrixCellStatus::Inconclusive,
            CellStatus::Cancelled => MatrixCellStatus::Cancelled,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, MatrixCellStatus::Queued | MatrixCellStatus::Running)
    }
}

/// Per-status cell counts. This is shared by internal and public snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MatrixStatusCounts {
    pub pass: u64,
    pub partial: u64,
    pub fail: u64,
    pub inconclusive: u64,
    pub cancelled: u64,
    pub queued: u64,
    pub running: u64,
    #[serde(rename = "notRun")]
    pub not_run: u64,
    #[serde(rename = "na")]
    pub not_applicable: u64,
    #[serde(rename = "notConfigured")]
    pub not_configured: u64,
}

impl MatrixStatusCounts {
    pub fn add(&mut self, status: MatrixCellStatus) {
        match status {
            MatrixCellStatus::Pass => self.pass += 1,
            MatrixCellStatus::Partial => self.partial += 1,
            MatrixCellStatus::Fail => self.fail += 1,
            MatrixCellStatus::Inconclusive => self.inconclusive += 1,
            MatrixCellStatus::Cancelled => self.cancelled += 1,
            MatrixCellStatus::Queued => self.queued += 1,
            MatrixCellStatus::Running => self.running += 1,
            MatrixCellStatus::NotRun => self.not_run += 1,
            MatrixCellStatus::NotApplicable => self.not_applicable += 1,
            MatrixCellStatus::NotConfigured => self.not_configured += 1,
        }
    }

    pub fn total(&self) -> u64 {
        self.pass
            + self.partial
            + self.fail
            + self.inconclusive
            + self.cancelled
            + self.queued
            + self.running
            + self.not_run
            + self.not_applicable
            + self.not_configured
    }
}

/// Agent row metadata retained in a matrix snapshot. This intentionally omits
/// binary paths, templates and notes.
#[derive(Clone, Debug)]
pub struct MatrixRow {
    pub agent_id: i64,
    pub key: String,
    pub name: String,
    pub client_family: String,
    pub protocol: Protocol,
    pub enabled: bool,
    pub public: bool,
    pub sort_order: i64,
    pub current_version: String,
}

impl MatrixRow {
    fn from_agent(agent: &Agent) -> Self {
        Self {
            agent_id: agent.id,
            key: agent.key.clone(),
            name: agent.name.clone(),
            client_family: agent.client_family.clone(),
            protocol: agent.protocol,
            enabled: agent.enabled,
            public: agent.public,
            sort_order: agent.sort_order,
            current_version: agent.last_version.clone(),
        }
    }
}

/// Provider column metadata retained in a matrix snapshot. This intentionally
/// omits target endpoints, keys, share IDs and notes.
#[derive(Clone, Debug)]
pub struct MatrixCol {
    pub provider_id: i64,
    pub key: String,
    pub name: String,
    pub name_en: String,
    pub provider_type: String,
    pub enabled: bool,
    pub public: bool,
    pub sort_order: i64,
    pub target_configured: bool,
    pub target_protocols: Vec<Protocol>,
}

impl MatrixCol {
    fn from_provider(provider: &Provider, target: Option<&Target>) -> Self {
        Self {
            provider_id: provider.id,
            key: provider.key.clone(),
            name: provider.name.clone(),
            name_en: provider.name_en.clone(),
            provider_type: provider.provider_type.clone(),
            enabled: provider.enabled,
            public: provider.public,
            sort_order: provider.sort_order,
            target_configured: target.is_some(),
            target_protocols: target.map(|t| t.protocols.clone()).unwrap_or_default(),
        }
    }
}

/// The small, non-secret subset of one scenario result needed for aggregation
/// and public display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScenarioOutcome {
    pub scenario: Scenario,
    pub status: StepStatus,
    pub reason_code: String,
    pub attempts: i64,
}

impl ScenarioOutcome {
    pub fn new(
        scenario: Scenario,
        status: StepStatus,
        reason_code: impl Into<String>,
        attempts: i64,
    ) -> Self {
        Self {
            scenario,
            status,
            reason_code: reason_code.into(),
            attempts,
        }
    }
}

/// The non-secret matrix-relevant subset of a cell result.
///
/// `base_host`, `share_id` and `reconcile_detail` are deliberately absent even
/// in this internal snapshot. The admin detail drawer can query the full row
/// separately when it needs them.
#[derive(Clone, Debug)]
pub struct MatrixCellResult {
    pub id: i64,
    pub run_id: i64,
    pub status: CellStatus,
    pub summary: String,
    pub agent_version: String,
    pub binary_sha256: String,
    pub protocol: String,
    pub model: String,
    pub router_version: String,
    pub reconcile_status: Option<ReconcileStatus>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub created_at: i64,
}

impl MatrixCellResult {
    fn from_result(result: &CellResult) -> Self {
        Self {
            id: result.id,
            run_id: result.run_id,
            status: result.status,
            summary: result.summary.clone(),
            agent_version: result.agent_version.clone(),
            binary_sha256: result.binary_sha256.clone(),
            protocol: result.protocol.clone(),
            model: result.model.clone(),
            router_version: result.router_version.clone(),
            reconcile_status: result.reconcile_status,
            input_tokens: result.input_tokens,
            output_tokens: result.output_tokens,
            started_at: result.started_at,
            finished_at: result.finished_at,
            duration_ms: result.duration_ms,
            created_at: result.created_at,
        }
    }

    pub fn tested_at(&self) -> i64 {
        self.finished_at.unwrap_or(self.created_at)
    }
}

/// One visible matrix cell.
#[derive(Clone, Debug)]
pub struct MatrixCell {
    pub agent_id: i64,
    pub provider_id: i64,
    pub agent_key: String,
    pub provider_key: String,
    pub availability: CellAvailability,
    pub status: MatrixCellStatus,
    pub result: Option<MatrixCellResult>,
    pub scenarios: Vec<ScenarioOutcome>,
    pub stale: bool,
    pub regressed: bool,
}

/// A complete visible matrix for one environment. Disabled agent rows and
/// provider columns have already been removed.
#[derive(Clone, Debug)]
pub struct MatrixSnapshot {
    pub environment_id: i64,
    pub generated_at: i64,
    pub rows: Vec<MatrixRow>,
    pub cols: Vec<MatrixCol>,
    /// Cells in row-major order, matching `rows` then `cols`.
    pub cells: Vec<MatrixCell>,
    pub counts: MatrixStatusCounts,
}

impl MatrixSnapshot {
    pub fn cell(&self, agent_id: i64, provider_id: i64) -> Option<&MatrixCell> {
        self.cells
            .iter()
            .find(|cell| cell.agent_id == agent_id && cell.provider_id == provider_id)
    }

    /// Build the structurally redacted public representation. Rows or columns
    /// whose `public` switch is off disappear here, along with every cell that
    /// references them.
    pub fn to_public(&self, environment: &Environment, settings: &Settings) -> PublicMatrix {
        debug_assert_eq!(self.environment_id, environment.id);
        let rows: Vec<&MatrixRow> = self.rows.iter().filter(|row| row.public).collect();
        let cols: Vec<&MatrixCol> = self.cols.iter().filter(|col| col.public).collect();
        let row_ids: HashSet<i64> = rows.iter().map(|row| row.agent_id).collect();
        let col_ids: HashSet<i64> = cols.iter().map(|col| col.provider_id).collect();

        let mut counts = MatrixStatusCounts::default();
        let mut latest_tested_at: Option<i64> = None;
        let mut cells = Vec::new();
        for cell in self
            .cells
            .iter()
            .filter(|cell| row_ids.contains(&cell.agent_id) && col_ids.contains(&cell.provider_id))
        {
            counts.add(cell.status);
            if let Some(result) = cell
                .result
                .as_ref()
                .filter(|_| cell.availability.is_runnable())
            {
                let tested_at = result.tested_at();
                latest_tested_at = Some(match latest_tested_at {
                    Some(current) => current.max(tested_at),
                    None => tested_at,
                });
            }
            cells.push(PublicCell::from_matrix_cell(
                cell,
                settings.public_show_models,
            ));
        }

        PublicMatrix {
            schema: PUBLIC_MATRIX_SCHEMA.to_string(),
            environment: PublicEnvironment::from_environment(
                environment,
                latest_tested_at.and_then(format_iso_utc),
            ),
            rows: rows.iter().map(|row| PublicRow::from_row(row)).collect(),
            cols: cols.iter().map(|col| PublicCol::from_col(col)).collect(),
            cells,
            counts,
        }
    }
}

/// Strip the well-known provider-type suffixes, leaving the product stem used
/// for native-agent matching: `claude_oauth` → `claude`, `opencode_zen` →
/// `opencode`, `deepseek_account` → `deepseek`. Types without a known suffix
/// are their own stem.
pub fn product_stem(provider_type: &str) -> &str {
    let trimmed = provider_type.trim();
    for suffix in ["_oauth", "_zen", "_account"] {
        if let Some(stem) = trimmed.strip_suffix(suffix) {
            return stem;
        }
    }
    trimmed
}

/// Whether `(agent, provider)` is a native pair: the agent's client family is
/// the provider's own product CLI, derived purely from names
/// (`claude_oauth` ↔ `claude-code`, `codex_oauth` ↔ `codex`,
/// `codebuddy_oauth` ↔ `codebuddy`, `opencode_zen` ↔ `opencode`). The match is
/// exact or hyphen-boundary prefixed, so `claude` matches `claude-code` but a
/// hypothetical `open` stem never matches `opencode`. Provider types with no
/// same-named CLI in the fleet (devin, workbuddy, deepseek today) simply have
/// no native pair; adding such an agent later activates the pairing without a
/// schema or code change.
///
/// Automatic scheduling is restricted to native pairs: continuous validation
/// of "the provider works with its own CLI" is the compatibility contract the
/// fleet exists to watch, while the full cross-product matrix would multiply
/// cost for marginal signal. Manual cell starts are unaffected by this
/// restriction.
pub fn is_native_pair(agent: &Agent, provider: &Provider) -> bool {
    let stem = product_stem(&provider.provider_type);
    if stem.is_empty() {
        return false;
    }
    let family = agent.client_family.trim();
    if family.is_empty() {
        return false;
    }
    family == stem
        || family
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with('-'))
}

/// Decide the target/protocol availability of one already visible cell,
/// implementing the target part of §3.2 in order: target presence, resolvable
/// endpoint/key, then protocol/model support. The first §3.2 condition
/// (enabled agent and provider) is handled by hiding the row or column before
/// cells are built, so a disabled pair never reaches this function.
///
/// The §8.2 `{{agent_key}}` case is `NotApplicable`: an agent with no Router
/// agent key cannot use a unified-entry URL parameterized by that key.
pub fn cell_availability(
    environment: &Environment,
    agent: &Agent,
    target: Option<&Target>,
) -> CellAvailability {
    let Some(target) = target else {
        return CellAvailability::NotConfigured;
    };
    if target.environment_id != environment.id {
        return CellAvailability::NotConfigured;
    }

    let raw_base = target.effective_base_url(environment);
    match resolve_base_url(&raw_base, agent.router_agent_key.trim()) {
        BaseUrlResolution::Resolved => {}
        BaseUrlResolution::MissingAgentKey => return CellAvailability::NotApplicable,
        BaseUrlResolution::Unresolvable => return CellAvailability::NotConfigured,
    }

    if target.effective_api_key(environment).is_empty() {
        return CellAvailability::NotConfigured;
    }

    if !target.serves(agent.protocol) || target.model_for(agent.protocol).trim().is_empty() {
        return CellAvailability::NotApplicable;
    }

    CellAvailability::Runnable
}

/// Shared by the Web submit action and the private jobs API.
pub(crate) fn submission_block(
    env: &Environment,
    agent: &Agent,
    provider: &Provider,
    target: Option<&Target>,
) -> Option<(u16, &'static str)> {
    if !env.allow_inference || !agent.enabled || !provider.enabled {
        Some((403, "disabled"))
    } else if !cell_availability(env, agent, target).is_runnable() {
        Some((422, "unsupported_or_unconfigured"))
    } else {
        None
    }
}

enum BaseUrlResolution {
    Resolved,
    MissingAgentKey,
    Unresolvable,
}

/// Resolve the only placeholder documented for target base URLs. Whitespace
/// inside braces is accepted because the template renderer trims placeholder
/// names (`{{ agent_key }}` is therefore equivalent to `{{agent_key}}`).
fn resolve_base_url(raw: &str, agent_key: &str) -> BaseUrlResolution {
    if raw.trim().is_empty() {
        return BaseUrlResolution::Unresolvable;
    }

    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(close) = after_open.find("}}") else {
            return BaseUrlResolution::Unresolvable;
        };
        let name = after_open[..close].trim();
        if name != "agent_key" {
            return BaseUrlResolution::Unresolvable;
        }
        if agent_key.is_empty() {
            return BaseUrlResolution::MissingAgentKey;
        }
        out.push_str(agent_key);
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);

    // Stray closing/opening braces cannot be produced by the documented
    // resolution format and would leave an unusable URL.
    if out.contains("{{") || out.contains("}}") {
        return BaseUrlResolution::Unresolvable;
    }
    if out.trim().trim_end_matches('/').is_empty() {
        BaseUrlResolution::Unresolvable
    } else {
        BaseUrlResolution::Resolved
    }
}

/// Better-is-higher rank for conclusive cell outcomes. Error/inconclusive,
/// cancelled and active states are not conclusions.
pub fn conclusion_rank(status: CellStatus) -> Option<u8> {
    match status {
        CellStatus::Pass => Some(3),
        CellStatus::Partial => Some(2),
        CellStatus::Fail => Some(1),
        CellStatus::Queued | CellStatus::Running | CellStatus::Error | CellStatus::Cancelled => {
            None
        }
    }
}

/// Whether the newest conclusive result in `results` is worse than the
/// previous conclusive result. `results` must belong to one cell; order does
/// not matter because result IDs define recency.
pub fn has_regression(results: &[CellResult]) -> bool {
    let refs: Vec<&CellResult> = results.iter().collect();
    regression_in_refs(&refs)
}

pub(crate) fn regression_in_refs(results: &[&CellResult]) -> bool {
    let mut conclusive: Vec<&CellResult> = results
        .iter()
        .copied()
        .filter(|result| conclusion_rank(result.status).is_some())
        .collect();
    if conclusive.len() < 2 {
        return false;
    }
    conclusive.sort_by_key(|result| result.id);
    let previous = conclusive[conclusive.len() - 2];
    let latest = conclusive[conclusive.len() - 1];
    previous.binary_sha256 == latest.binary_sha256
        && previous.agent_version == latest.agent_version
        && previous.model == latest.model
        && conclusion_rank(latest.status).unwrap() < conclusion_rank(previous.status).unwrap()
}

/// Test time used for freshness and public display.
pub fn result_tested_at(result: &CellResult) -> i64 {
    result.finished_at.unwrap_or(result.created_at)
}

/// Whether a displayed result is stale.
///
/// Time-based staleness is strict age (`>` `stale_after_days`), not equality.
/// Agent versions are compared exactly as required by the plan. Router versions
/// are compared only when the current version input is non-empty; an empty
/// input means the Router version is unknown and cannot make a result stale.
/// Active queued/running rows are never marked stale while they are still the
/// live attempt. Finished inconclusive/cancelled rows can be stale: unlike
/// regression, freshness describes how current the displayed evidence is, not
/// whether it was a compatibility conclusion.
/// Why a displayed result is stale. Each variant carries the compared values
/// so the UI can explain the reason without recomputing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleReason {
    /// Evidence age exceeded the configured `stale_after_days` limit.
    Age { tested_at: i64, limit_days: i64 },
    /// The CLI version moved since the evidence was gathered.
    AgentVersion { tested: String, current: String },
    /// The Router version moved since the evidence was gathered.
    RouterVersion { tested: String, current: String },
}

/// All reasons the displayed result is stale, in check order. An empty vec
/// means fresh. Active queued/running rows have no reasons while they are
/// still the live attempt.
pub fn staleness_reasons(
    result: &CellResult,
    agent: &Agent,
    settings: &Settings,
    current_router_version: &str,
    now_millis: i64,
) -> Vec<StaleReason> {
    if result.status.is_active() {
        return Vec::new();
    }
    let mut reasons = Vec::new();

    if settings.stale_after_days > 0 {
        let limit = settings.stale_after_days.saturating_mul(MILLIS_PER_DAY);
        let age = now_millis.saturating_sub(result_tested_at(result));
        if age > limit {
            reasons.push(StaleReason::Age {
                tested_at: result_tested_at(result),
                limit_days: settings.stale_after_days,
            });
        }
    }

    if result.agent_version != agent.last_version
        || (!agent.last_binary_sha256.is_empty()
            && result.binary_sha256 != agent.last_binary_sha256)
    {
        reasons.push(StaleReason::AgentVersion {
            tested: result.agent_version.clone(),
            current: agent.last_version.clone(),
        });
    }

    let current_router_version = current_router_version.trim();
    if !current_router_version.is_empty() && result.router_version != current_router_version {
        reasons.push(StaleReason::RouterVersion {
            tested: result.router_version.clone(),
            current: current_router_version.to_string(),
        });
    }

    reasons
}

pub fn is_stale_result(
    result: &CellResult,
    agent: &Agent,
    settings: &Settings,
    current_router_version: &str,
    now_millis: i64,
) -> bool {
    !staleness_reasons(result, agent, settings, current_router_version, now_millis).is_empty()
}

/// Aggregate scenario outcomes using §3.3. Skipped scenarios do not
/// participate; cancellation means the cell never reached a final conclusion.
pub fn aggregate_cell_status(outcomes: &[ScenarioOutcome]) -> CellStatus {
    let participating: Vec<&ScenarioOutcome> = outcomes
        .iter()
        .filter(|outcome| outcome.status != StepStatus::Skipped)
        .collect();
    if participating.is_empty() {
        return CellStatus::Error;
    }

    if participating
        .iter()
        .any(|outcome| outcome.status == StepStatus::Cancelled)
    {
        return CellStatus::Cancelled;
    }

    let has_fail = participating
        .iter()
        .any(|outcome| outcome.status == StepStatus::Fail);
    if has_fail {
        let basic_passed = participating.iter().any(|outcome| {
            outcome.scenario == Scenario::Basic && outcome.status == StepStatus::Pass
        });
        return if basic_passed {
            CellStatus::Partial
        } else {
            CellStatus::Fail
        };
    }

    if participating
        .iter()
        .any(|outcome| outcome.status == StepStatus::Error)
    {
        return CellStatus::Error;
    }

    CellStatus::Pass
}

/// Build the fixed, non-free-text cell summary described by §6.9/§10.5.
/// Passing cells have an empty summary.
pub fn build_cell_summary(outcomes: &[ScenarioOutcome]) -> String {
    summarize_scenarios(outcomes).1
}

/// Return the aggregate cell status and its machine-safe human summary.
///
/// The summary is assembled exclusively from fixed scenario/status labels,
/// whitelisted reason-code explanations and the numeric attempt count. It never
/// interpolates command lines, output excerpts, URLs or other raw evidence.
pub fn summarize_scenarios(outcomes: &[ScenarioOutcome]) -> (CellStatus, String) {
    let status = aggregate_cell_status(outcomes);
    if status == CellStatus::Pass || outcomes.is_empty() {
        return (status, String::new());
    }

    let mut ordered: Vec<&ScenarioOutcome> = outcomes.iter().collect();
    ordered.sort_by_key(|outcome| outcome.scenario);

    let primary = match status {
        CellStatus::Partial | CellStatus::Fail => ordered
            .iter()
            .copied()
            .find(|outcome| outcome.status == StepStatus::Fail)
            .or_else(|| {
                ordered
                    .iter()
                    .copied()
                    .find(|outcome| outcome.status == StepStatus::Error)
            }),
        CellStatus::Error => ordered
            .iter()
            .copied()
            .find(|outcome| outcome.status == StepStatus::Error)
            .or_else(|| {
                ordered
                    .iter()
                    .copied()
                    .find(|outcome| outcome.status == StepStatus::Skipped)
            }),
        CellStatus::Cancelled => ordered
            .iter()
            .copied()
            .find(|outcome| outcome.status == StepStatus::Cancelled),
        CellStatus::Queued | CellStatus::Running | CellStatus::Pass => None,
    };

    let Some(primary) = primary else {
        return (status, String::new());
    };
    let attempts = if primary.attempts > 1 {
        format!("（{} 次尝试）", primary.attempts)
    } else {
        String::new()
    };
    let summary = format!(
        "{}{}：{}{}",
        primary.scenario.label(),
        primary.status.label(),
        reason_label(&primary.reason_code, primary.scenario),
        attempts
    );
    (status, summary)
}

fn reason_label(reason_code: &str, scenario: Scenario) -> String {
    let code = reason_code.trim();
    if let Some(http_code) = code.strip_prefix("http_") {
        if http_code.len() == 3 && http_code.chars().all(|c| c.is_ascii_digit()) {
            return format!("HTTP {http_code}");
        }
    }

    match code {
        "ok" => "命中期望回答".to_string(),
        "ok_nonzero_exit" => "命中期望回答，退出码非 0".to_string(),
        "spawn_failed" => "无法启动 Agent".to_string(),
        "cancelled" => "已取消".to_string(),
        "auth" => "HTTP 401/403 认证失败".to_string(),
        "billing" => "HTTP 402 计费或额度不足".to_string(),
        "timeout" => "超时".to_string(),
        "rate_limited" => "HTTP 429".to_string(),
        "upstream_unavailable" => "上游不可用".to_string(),
        "stream_unterminated" => "流未正常结束".to_string(),
        "parse_error" => "输出解析失败".to_string(),
        "answer_missing" => match scenario {
            Scenario::Basic => "回答中没有计算结果".to_string(),
            Scenario::Tool | Scenario::MultiTurn => "回答中没有口令".to_string(),
        },
        "agent_error" => "Agent 异常退出".to_string(),
        "skipped:no_continue_template" => "无续聊参数".to_string(),
        "budget_exhausted" => "预算用尽".to_string(),
        "env_unhealthy" => "测试环境不可用".to_string(),
        "interrupted" => "服务重启中断".to_string(),
        _ => "未记录原因".to_string(),
    }
}

/// Reason codes are public only because they are a fixed enum-like vocabulary.
/// Unknown strings are withheld rather than risk turning a database value into
/// a free-text side channel.
pub fn is_public_reason_code(reason_code: &str) -> bool {
    let code = reason_code.trim();
    if let Some(http_code) = code.strip_prefix("http_") {
        if http_code.len() == 3 && http_code.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    matches!(
        code,
        "ok" | "ok_nonzero_exit"
            | "spawn_failed"
            | "cancelled"
            | "auth"
            | "billing"
            | "timeout"
            | "rate_limited"
            | "upstream_unavailable"
            | "stream_unterminated"
            | "parse_error"
            | "answer_missing"
            | "agent_error"
            | "skipped:no_continue_template"
            | "budget_exhausted"
            | "env_unhealthy"
            | "interrupted"
    )
}

/// Build the complete in-memory snapshot for one environment.
///
/// `cell_results` may contain either only the newest rows or full history. Full
/// history is preferred: regression detection compares the latest two
/// conclusive outcomes. Rows for other environments are ignored.
#[allow(clippy::too_many_arguments)]
pub fn build_matrix_snapshot(
    environment: &Environment,
    agents: &[Agent],
    providers: &[Provider],
    targets: &[Target],
    cell_results: &[CellResult],
    scenario_results: &[ScenarioResult],
    settings: &Settings,
    current_router_version: &str,
    now_millis: i64,
) -> MatrixSnapshot {
    let mut visible_agents: Vec<&Agent> = agents.iter().filter(|agent| agent.enabled).collect();
    visible_agents.sort_by_key(|agent| (agent.sort_order, agent.id));
    let mut visible_providers: Vec<&Provider> = providers
        .iter()
        .filter(|provider| provider.enabled)
        .collect();
    visible_providers.sort_by_key(|provider| (provider.sort_order, provider.id));

    let mut targets_by_pair: HashMap<(i64, i64), &Target> = HashMap::new();
    for target in targets {
        if target.environment_id == environment.id {
            targets_by_pair.insert((target.provider_id, target.environment_id), target);
        }
    }

    let mut results_by_cell: HashMap<(i64, i64), Vec<&CellResult>> = HashMap::new();
    for result in cell_results {
        if result.environment_id == environment.id {
            results_by_cell
                .entry((result.agent_id, result.provider_id))
                .or_default()
                .push(result);
        }
    }

    let mut scenarios_by_cell_result: HashMap<i64, Vec<&ScenarioResult>> = HashMap::new();
    for scenario_result in scenario_results {
        scenarios_by_cell_result
            .entry(scenario_result.cell_result_id)
            .or_default()
            .push(scenario_result);
    }

    let rows: Vec<MatrixRow> = visible_agents
        .iter()
        .map(|agent| MatrixRow::from_agent(agent))
        .collect();
    let cols: Vec<MatrixCol> = visible_providers
        .iter()
        .map(|provider| {
            let target = targets_by_pair.get(&(provider.id, environment.id)).copied();
            MatrixCol::from_provider(provider, target)
        })
        .collect();

    let mut cells = Vec::with_capacity(rows.len() * cols.len());
    let mut counts = MatrixStatusCounts::default();
    for agent in visible_agents.iter().copied() {
        for provider in visible_providers.iter().copied() {
            let target = targets_by_pair.get(&(provider.id, environment.id)).copied();
            let availability = cell_availability(environment, agent, target);

            let mut history = results_by_cell
                .remove(&(agent.id, provider.id))
                .unwrap_or_default();
            history.sort_by_key(|result| result.id);
            let latest = history.last().copied();
            let result = latest.map(MatrixCellResult::from_result);
            let scenarios = latest
                .map(|cell| collect_scenario_outcomes(scenarios_by_cell_result.get(&cell.id)))
                .unwrap_or_default();

            let status = match availability {
                CellAvailability::NotConfigured => MatrixCellStatus::NotConfigured,
                CellAvailability::NotApplicable => MatrixCellStatus::NotApplicable,
                CellAvailability::Runnable => latest
                    .map(|cell| MatrixCellStatus::from_cell_status(cell.status))
                    .unwrap_or(MatrixCellStatus::NotRun),
            };
            let stale = availability.is_runnable()
                && latest
                    .map(|cell| {
                        is_stale_result(cell, agent, settings, current_router_version, now_millis)
                    })
                    .unwrap_or(false);
            let regressed = availability.is_runnable() && regression_in_refs(&history);

            counts.add(status);
            cells.push(MatrixCell {
                agent_id: agent.id,
                provider_id: provider.id,
                agent_key: agent.key.clone(),
                provider_key: provider.key.clone(),
                availability,
                status,
                result,
                scenarios,
                stale,
                regressed,
            });
        }
    }

    MatrixSnapshot {
        environment_id: environment.id,
        generated_at: now_millis,
        rows,
        cols,
        cells,
        counts,
    }
}

fn collect_scenario_outcomes(results: Option<&Vec<&ScenarioResult>>) -> Vec<ScenarioOutcome> {
    let Some(results) = results else {
        return Vec::new();
    };

    // Guard against duplicate scenario rows by retaining the newest one.
    let mut newest: HashMap<Scenario, &ScenarioResult> = HashMap::new();
    for result in results.iter().copied() {
        let Some(scenario) = Scenario::parse(&result.scenario) else {
            continue;
        };
        match newest.get(&scenario) {
            Some(existing) if existing.id >= result.id => {}
            _ => {
                newest.insert(scenario, result);
            }
        }
    }

    Scenario::ALL
        .into_iter()
        .filter_map(|scenario| {
            newest.get(&scenario).map(|result| {
                ScenarioOutcome::new(
                    scenario,
                    result.status,
                    result.reason_code.trim(),
                    result.attempts,
                )
            })
        })
        .collect()
}

/// Convenience free-function wrapper around `MatrixSnapshot::to_public`.
pub fn public_matrix(
    snapshot: &MatrixSnapshot,
    environment: &Environment,
    settings: &Settings,
) -> PublicMatrix {
    snapshot.to_public(environment, settings)
}

/// Public environment metadata. Contains only fields whitelisted in §10.5.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicEnvironment {
    pub slug: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_en: Option<String>,
    pub revision: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

impl PublicEnvironment {
    fn from_environment(environment: &Environment, updated_at: Option<String>) -> Self {
        let title = if environment.public_title.trim().is_empty() {
            environment.name.clone()
        } else {
            environment.public_title.clone()
        };
        let title_en = if environment.public_title_en.trim().is_empty() {
            None
        } else {
            Some(environment.public_title_en.clone())
        };
        Self {
            slug: environment.slug.clone(),
            title,
            title_en,
            revision: environment.revision,
            updated_at,
        }
    }
}

/// Public agent row. Contains only §10.5-whitelisted fields.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicRow {
    pub key: String,
    pub name: String,
    pub protocol: String,
    pub client_family: String,
    pub version: String,
}

impl PublicRow {
    fn from_row(row: &MatrixRow) -> Self {
        Self {
            key: row.key.clone(),
            name: row.name.clone(),
            protocol: row.protocol.as_str().to_string(),
            client_family: row.client_family.clone(),
            version: row.current_version.clone(),
        }
    }
}

/// Public provider column. Contains only §10.5-whitelisted fields.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicCol {
    pub key: String,
    pub name: String,
    pub name_en: String,
    pub provider_type: String,
}

impl PublicCol {
    fn from_col(col: &MatrixCol) -> Self {
        Self {
            key: col.key.clone(),
            name: col.name.clone(),
            name_en: col.name_en.clone(),
            provider_type: col.provider_type.clone(),
        }
    }
}

/// Fixed-key scenario object used in public JSON. It serializes as an object
/// with `basic`, `tool` and `multi_turn` keys in scenario order; absent
/// scenarios are omitted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PublicScenarioMap<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub basic: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_turn: Option<T>,
}

impl<T> PublicScenarioMap<T> {
    pub fn insert(&mut self, scenario: Scenario, value: T) -> Option<T> {
        let slot = match scenario {
            Scenario::Basic => &mut self.basic,
            Scenario::Tool => &mut self.tool,
            Scenario::MultiTurn => &mut self.multi_turn,
        };
        slot.replace(value)
    }

    pub fn is_empty(&self) -> bool {
        self.basic.is_none() && self.tool.is_none() && self.multi_turn.is_none()
    }
}

fn scenario_map_is_empty<T>(map: &PublicScenarioMap<T>) -> bool {
    map.is_empty()
}

/// Public matrix cell. This type has no fields for endpoint hosts, share IDs,
/// keys, command lines, output excerpts, notes or reconciliation request IDs.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicCell {
    pub agent: String,
    pub provider: String,
    pub status: MatrixCellStatus,
    /// Scenario key (`basic`, `tool`, `multi_turn`) to status. Kept as an
    /// object to match the documented JSON shape.
    pub scenarios: PublicScenarioMap<String>,
    /// Parallel object of scenario key to fixed reason code. Empty codes and
    /// unrecognized non-whitelist strings are omitted.
    #[serde(skip_serializing_if = "scenario_map_is_empty")]
    pub scenario_reasons: PublicScenarioMap<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub agent_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tested_at: Option<String>,
    pub stale: bool,
    pub regressed: bool,
    /// Yes/no answer only: `true` means reconciliation matched. Pending,
    /// missing, skipped and absent reconciliation data are all `false`.
    pub reconcile_matched: bool,
    /// Regenerated from whitelisted scenario outcomes; the stored summary
    /// string is never copied into the public view.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl PublicCell {
    fn from_matrix_cell(cell: &MatrixCell, show_model: bool) -> Self {
        // Once a cell is currently unconfigured or not applicable, historical
        // evidence is not part of the displayed state and must not leak into
        // the public representation as if it were current.
        let result = if cell.availability.is_runnable() {
            cell.result.as_ref()
        } else {
            None
        };

        let mut scenarios = PublicScenarioMap::default();
        let mut scenario_reasons = PublicScenarioMap::default();
        if result.is_some() {
            for outcome in &cell.scenarios {
                scenarios.insert(
                    outcome.scenario,
                    public_step_status(outcome.status).to_string(),
                );
                if is_public_reason_code(&outcome.reason_code) {
                    scenario_reasons
                        .insert(outcome.scenario, outcome.reason_code.trim().to_string());
                }
            }
        }

        let result_is_final = result
            .map(|cell_result| !cell_result.status.is_active())
            .unwrap_or(false);
        let summary = if result_is_final {
            build_cell_summary(&cell.scenarios)
        } else {
            String::new()
        };
        let model = if show_model {
            result.and_then(|cell_result| {
                let model = cell_result.model.trim();
                if model.is_empty() {
                    None
                } else {
                    Some(model.to_string())
                }
            })
        } else {
            None
        };

        Self {
            agent: cell.agent_key.clone(),
            provider: cell.provider_key.clone(),
            status: cell.status,
            scenarios,
            scenario_reasons,
            agent_version: result
                .map(|cell_result| cell_result.agent_version.clone())
                .unwrap_or_default(),
            tested_at: result.and_then(|cell_result| format_iso_utc(cell_result.tested_at())),
            stale: cell.stale,
            regressed: cell.regressed,
            reconcile_matched: result
                .map(|cell_result| cell_result.reconcile_status == Some(ReconcileStatus::Matched))
                .unwrap_or(false),
            summary,
            model,
        }
    }
}

fn public_step_status(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Pass => "pass",
        StepStatus::Fail => "fail",
        StepStatus::Error => "inconclusive",
        StepStatus::Skipped => "skipped",
        StepStatus::Cancelled => "cancelled",
    }
}

/// Structurally redacted public matrix. The serialized field names follow the
/// documented JSON example: rows are emitted as `agents`, columns as
/// `providers`, and object field names are camelCase.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicMatrix {
    pub schema: String,
    pub environment: PublicEnvironment,
    #[serde(rename = "agents")]
    pub rows: Vec<PublicRow>,
    #[serde(rename = "providers")]
    pub cols: Vec<PublicCol>,
    pub cells: Vec<PublicCell>,
    pub counts: MatrixStatusCounts,
}

fn format_iso_utc(millis: i64) -> Option<String> {
    let seconds = millis.div_euclid(1000);
    let nanos = (millis.rem_euclid(1000) * 1_000_000) as u32;
    chrono::DateTime::from_timestamp(seconds, nanos)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::OutputFormat;

    const NOW: i64 = 1_800_000_000_000; // 2027-01-15T08:00:00Z
    const DAY: i64 = MILLIS_PER_DAY;

    fn environment() -> Environment {
        Environment {
            id: 1,
            slug: "test".to_string(),
            name: "测试环境".to_string(),
            router_url: "https://router.test".to_string(),
            admin_email: "".to_string(),
            default_base_url: "https://secret-base-host.example".to_string(),
            default_api_key: "target-secret-api-key".to_string(),
            read_token: "read-token".to_string(),
            allow_inference: true,
            public: true,
            public_title: "测试环境".to_string(),
            public_title_en: "Test".to_string(),
            revision: 42,
            notes: "secret-notes".to_string(),
            sort_order: 0,
        }
    }

    fn agent(id: i64) -> Agent {
        Agent {
            id,
            key: format!("agent-{id}"),
            name: format!("Agent {id}"),
            client_family: format!("family-{id}"),
            router_agent_key: "claude-code".to_string(),
            protocol: Protocol::Messages,
            preset_key: None,
            binary_path: "/opt/agent".to_string(),
            version_args: "--version".to_string(),
            args_template: String::new(),
            continue_template: String::new(),
            env_template: String::new(),
            files_template: String::new(),
            output_format: OutputFormat::GenericJson,
            timeout_secs: 180,
            use_tap: true,
            enabled: true,
            public: true,
            sort_order: id,
            notes: "secret-agent-notes".to_string(),
            last_version: "1.2.3".to_string(),
            last_binary_sha256: "abc".to_string(),
            version_checked_at: Some(NOW),
        }
    }

    fn provider(id: i64) -> Provider {
        Provider {
            id,
            key: format!("provider-{id}"),
            name: format!("供应商 {id}"),
            name_en: format!("Provider {id}"),
            provider_type: format!("provider_type_{id}"),
            family_id: format!("family.{id}"),
            icon: String::new(),
            enabled: true,
            public: true,
            sort_order: id,
            notes: "secret-provider-notes".to_string(),
        }
    }

    fn target(provider_id: i64) -> Target {
        Target {
            id: provider_id,
            provider_id,
            environment_id: 1,
            base_url: String::new(),
            api_key: String::new(),
            share_id: "secret-share-id".to_string(),
            protocols: vec![Protocol::Messages],
            model_messages: "secret-model-name".to_string(),
            model_responses: String::new(),
            model_chat: String::new(),
            model_generate_content: String::new(),
            min_interval_secs: 15,
            last_check_status: String::new(),
            last_check_at: None,
            notes: "secret-target-notes".to_string(),
            updated_at: NOW,
        }
    }

    fn cell_result(id: i64, status: CellStatus, finished_at: i64) -> CellResult {
        CellResult {
            id,
            run_id: id,
            environment_id: 1,
            agent_id: 1,
            provider_id: 1,
            status,
            summary: String::new(),
            agent_version: "1.2.3".to_string(),
            binary_sha256: "abc".to_string(),
            protocol: "messages".to_string(),
            model: "secret-model-name".to_string(),
            base_host: "secret-base-host".to_string(),
            share_id: "secret-share-id".to_string(),
            router_version: "router-1".to_string(),
            reconcile_status: Some(ReconcileStatus::Matched),
            reconcile_detail: "secret-reconcile-detail".to_string(),
            input_tokens: Some(1),
            output_tokens: Some(1),
            started_at: Some(finished_at - 1000),
            finished_at: Some(finished_at),
            duration_ms: Some(1000),
            created_at: finished_at - 1000,
        }
    }

    // ---------- native-pair derivation ----------

    fn native_case(family: &str, provider_type: &str) -> bool {
        let mut a = agent(1);
        a.client_family = family.to_string();
        let mut p = provider(1);
        p.provider_type = provider_type.to_string();
        is_native_pair(&a, &p)
    }

    #[test]
    fn product_stem_strips_known_suffixes() {
        assert_eq!(product_stem("claude_oauth"), "claude");
        assert_eq!(product_stem("codex_oauth"), "codex");
        assert_eq!(product_stem("opencode_zen"), "opencode");
        assert_eq!(product_stem("deepseek_account"), "deepseek");
        assert_eq!(product_stem("custom"), "custom");
    }

    #[test]
    fn native_pairs_are_the_providers_own_product_cli() {
        // The pairings the fleet is built around.
        assert!(native_case("claude-code", "claude_oauth"));
        assert!(native_case("codex", "codex_oauth"));
        assert!(native_case("codebuddy", "codebuddy_oauth"));
        assert!(native_case("opencode", "opencode_zen"));
    }

    #[test]
    fn cross_product_pairs_are_not_native() {
        assert!(!native_case("codex", "claude_oauth"));
        assert!(!native_case("claude-code", "codex_oauth"));
        assert!(!native_case("grok", "codebuddy_oauth"));
        assert!(!native_case("opencode", "codex_oauth"));
    }

    #[test]
    fn provider_types_without_a_cli_in_the_fleet_have_no_native_pair() {
        // devin / workbuddy / deepseek have no same-named agent today.
        for family in [
            "claude-code",
            "codex",
            "opencode",
            "pi",
            "codebuddy",
            "grok",
            "freehand",
        ] {
            assert!(!native_case(family, "devin_oauth"));
            assert!(!native_case(family, "workbuddy_oauth"));
            assert!(!native_case(family, "deepseek_account"));
        }
        // Once such a CLI joins the fleet the pairing activates by name.
        assert!(native_case("workbuddy", "workbuddy_oauth"));
        assert!(native_case("devin", "devin_oauth"));
    }

    #[test]
    fn native_matching_respects_the_hyphen_boundary() {
        // `claude` matches `claude-code` because the suffix starts at a hyphen…
        assert!(native_case("claude-code", "claude_oauth"));
        assert!(native_case("claude", "claude_oauth"));
        // …but a hypothetical `open` stem must never swallow `opencode`.
        assert!(!native_case("opencode", "open_oauth"));
        // `code` is a prefix of `codebuddy` without a boundary: not native.
        assert!(!native_case("codebuddy", "code_oauth"));
        // Empty inputs never pair.
        assert!(!native_case("", "claude_oauth"));
        assert!(!native_case("claude-code", ""));
    }

    fn scenario_result(
        cell_result_id: i64,
        scenario: Scenario,
        status: StepStatus,
        reason: &str,
        attempts: i64,
    ) -> ScenarioResult {
        ScenarioResult {
            id: cell_result_id * 10 + scenario as i64,
            cell_result_id,
            scenario: scenario.as_str().to_string(),
            status,
            reason_code: reason.to_string(),
            detail: "secret-detail".to_string(),
            attempts,
            exit_code: Some(0),
            duration_ms: Some(10),
            command: "secret-command".to_string(),
            expected: "expected".to_string(),
            assistant_text: "assistant".to_string(),
            tool_calls: None,
            stdout_excerpt: "secret-stdout".to_string(),
            stderr_excerpt: "secret-stderr".to_string(),
            artifact_path: "secret-artifact".to_string(),
            created_at: NOW,
        }
    }

    fn outcome(
        scenario: Scenario,
        status: StepStatus,
        reason: &str,
        attempts: i64,
    ) -> ScenarioOutcome {
        ScenarioOutcome::new(scenario, status, reason, attempts)
    }

    #[test]
    fn availability_covers_all_section_3_2_branches() {
        let env = environment();
        let agent = agent(1);
        let target = target(1);

        assert_eq!(
            cell_availability(&env, &agent, None),
            CellAvailability::NotConfigured
        );
        assert_eq!(
            cell_availability(&env, &agent, Some(&target)),
            CellAvailability::Runnable
        );

        let mut other_environment = target.clone();
        other_environment.environment_id = 2;
        assert_eq!(
            cell_availability(&env, &agent, Some(&other_environment)),
            CellAvailability::NotConfigured
        );

        let mut sparse_env = environment();
        sparse_env.default_base_url.clear();
        sparse_env.default_api_key.clear();
        let mut own_endpoint = target.clone();
        own_endpoint.base_url = "https://target.example/".to_string();
        own_endpoint.api_key = "target-key".to_string();
        assert_eq!(
            cell_availability(&sparse_env, &agent, Some(&own_endpoint)),
            CellAvailability::Runnable
        );

        let mut no_key_env = environment();
        no_key_env.default_api_key.clear();
        assert_eq!(
            cell_availability(&no_key_env, &agent, Some(&target)),
            CellAvailability::NotConfigured
        );

        let mut no_base_env = environment();
        no_base_env.default_base_url.clear();
        assert_eq!(
            cell_availability(&no_base_env, &agent, Some(&target)),
            CellAvailability::NotConfigured
        );

        let mut no_protocol = target.clone();
        no_protocol.protocols.clear();
        assert_eq!(
            cell_availability(&env, &agent, Some(&no_protocol)),
            CellAvailability::NotApplicable
        );

        let mut no_model = target.clone();
        no_model.model_messages.clear();
        assert_eq!(
            cell_availability(&env, &agent, Some(&no_model)),
            CellAvailability::NotApplicable
        );
    }

    #[test]
    fn availability_agent_key_placeholder_is_not_applicable_without_router_key() {
        let env = environment();
        let mut agent = agent(1);
        agent.router_agent_key.clear();
        let mut target = target(1);
        target.base_url = "https://router.test/agent/{{ agent_key }}".to_string();

        assert_eq!(
            cell_availability(&env, &agent, Some(&target)),
            CellAvailability::NotApplicable
        );

        agent.router_agent_key = "claude-code".to_string();
        assert_eq!(
            cell_availability(&env, &agent, Some(&target)),
            CellAvailability::Runnable
        );

        let mut unknown_placeholder = target.clone();
        unknown_placeholder.base_url = "https://router.test/{{unknown}}".to_string();
        assert_eq!(
            cell_availability(&env, &agent, Some(&unknown_placeholder)),
            CellAvailability::NotConfigured
        );
    }

    #[test]
    fn snapshot_hides_disabled_rows_and_columns_and_uses_newest_result() {
        let env = environment();
        let agent1 = agent(1);
        let mut disabled_agent = agent(2);
        disabled_agent.enabled = false;
        let provider1 = provider(1);
        let mut disabled_provider = provider(2);
        disabled_provider.enabled = false;
        let targets = vec![target(1), target(2)];
        let old = cell_result(1, CellStatus::Pass, NOW - 10_000);
        let new = cell_result(2, CellStatus::Fail, NOW - 1_000);
        // Deliberately unordered: result IDs, not input order, define recency.
        let results = vec![new, old];
        let scenarios = vec![scenario_result(
            2,
            Scenario::Basic,
            StepStatus::Fail,
            "answer_missing",
            1,
        )];

        let snapshot = build_matrix_snapshot(
            &env,
            &[agent1, disabled_agent],
            &[provider1, disabled_provider],
            &targets,
            &results,
            &scenarios,
            &Settings::default(),
            "router-1",
            NOW,
        );

        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.cols.len(), 1);
        assert_eq!(snapshot.cells.len(), 1);
        let cell = &snapshot.cells[0];
        assert_eq!(cell.status, MatrixCellStatus::Fail);
        assert_eq!(cell.result.as_ref().unwrap().id, 2);
        assert_eq!(cell.scenarios.len(), 1);
        assert!(!cell.stale);
    }

    #[test]
    fn no_result_and_unrunnable_cells_get_display_only_states() {
        let env = environment();
        let agent = agent(1);
        let provider = provider(1);
        let settings = Settings::default();

        let snapshot = build_matrix_snapshot(
            &env,
            std::slice::from_ref(&agent),
            std::slice::from_ref(&provider),
            &[],
            &[],
            &[],
            &settings,
            "",
            NOW,
        );
        assert_eq!(snapshot.cells[0].status, MatrixCellStatus::NotConfigured);

        let mut unsupported = target(1);
        unsupported.protocols.clear();
        let snapshot = build_matrix_snapshot(
            &env,
            std::slice::from_ref(&agent),
            std::slice::from_ref(&provider),
            &[unsupported],
            &[],
            &[],
            &settings,
            "",
            NOW,
        );
        assert_eq!(snapshot.cells[0].status, MatrixCellStatus::NotApplicable);

        let snapshot = build_matrix_snapshot(
            &env,
            std::slice::from_ref(&agent),
            std::slice::from_ref(&provider),
            &[target(1)],
            &[],
            &[],
            &settings,
            "",
            NOW,
        );
        assert_eq!(snapshot.cells[0].status, MatrixCellStatus::NotRun);
    }

    #[test]
    fn stale_rules_cover_age_agent_version_and_router_version() {
        let agent = agent(1);
        let settings = Settings {
            stale_after_days: 60,
            ..Settings::default()
        };

        let old = cell_result(1, CellStatus::Pass, NOW - 61 * DAY - 1);
        assert!(is_stale_result(&old, &agent, &settings, "router-1", NOW));

        let exactly_at_limit = cell_result(2, CellStatus::Pass, NOW - 60 * DAY);
        assert!(!is_stale_result(
            &exactly_at_limit,
            &agent,
            &settings,
            "router-1",
            NOW
        ));

        let mut wrong_agent_version = exactly_at_limit.clone();
        wrong_agent_version.agent_version = "1.2.2".to_string();
        assert!(is_stale_result(
            &wrong_agent_version,
            &agent,
            &settings,
            "router-1",
            NOW
        ));

        let mut wrong_router_version = exactly_at_limit.clone();
        wrong_router_version.router_version = "router-old".to_string();
        assert!(is_stale_result(
            &wrong_router_version,
            &agent,
            &settings,
            "router-1",
            NOW
        ));
        assert!(!is_stale_result(
            &wrong_router_version,
            &agent,
            &settings,
            "",
            NOW
        ));

        let running = cell_result(3, CellStatus::Running, NOW - 90 * DAY);
        assert!(!is_stale_result(
            &running, &agent, &settings, "router-1", NOW
        ));
    }

    #[test]
    fn regression_compares_latest_two_conclusive_results_only() {
        let pass_old = cell_result(1, CellStatus::Pass, NOW - 5 * DAY);
        let partial = cell_result(2, CellStatus::Partial, NOW - 4 * DAY);
        let fail_new = cell_result(3, CellStatus::Fail, NOW - 3 * DAY);
        let pass_new = cell_result(4, CellStatus::Pass, NOW - 2 * DAY);
        let error_newer = cell_result(5, CellStatus::Error, NOW - DAY);
        let cancelled_newer = cell_result(6, CellStatus::Cancelled, NOW - 1000);

        assert!(has_regression(&[pass_old.clone(), fail_new.clone()]));
        assert!(!has_regression(&[fail_new.clone(), pass_new.clone()]));
        assert!(has_regression(&[pass_old.clone(), partial.clone()]));

        // Error/cancelled rows do not reset the comparison baseline.
        assert!(has_regression(&[
            pass_old.clone(),
            error_newer.clone(),
            fail_new.clone()
        ]));
        assert!(!has_regression(&[fail_new, pass_new, cancelled_newer]));
        assert!(!has_regression(&[pass_old, error_newer]));
    }

    #[test]
    fn aggregation_and_summary_follow_fixed_reason_code_rules() {
        assert_eq!(
            aggregate_cell_status(&[
                outcome(Scenario::Basic, StepStatus::Pass, "ok", 1),
                outcome(Scenario::Tool, StepStatus::Pass, "ok", 1),
                outcome(
                    Scenario::MultiTurn,
                    StepStatus::Skipped,
                    "skipped:no_continue_template",
                    1
                ),
            ]),
            CellStatus::Pass
        );
        assert_eq!(
            aggregate_cell_status(&[
                outcome(Scenario::Basic, StepStatus::Pass, "ok", 1),
                outcome(Scenario::Tool, StepStatus::Fail, "answer_missing", 2),
            ]),
            CellStatus::Partial
        );
        assert_eq!(
            aggregate_cell_status(&[
                outcome(Scenario::Basic, StepStatus::Error, "rate_limited", 1),
                outcome(Scenario::Tool, StepStatus::Fail, "answer_missing", 1),
            ]),
            CellStatus::Fail
        );
        assert_eq!(
            aggregate_cell_status(&[
                outcome(Scenario::Basic, StepStatus::Pass, "ok", 1),
                outcome(Scenario::Tool, StepStatus::Error, "timeout", 1),
            ]),
            CellStatus::Error
        );
        assert_eq!(
            aggregate_cell_status(&[outcome(
                Scenario::MultiTurn,
                StepStatus::Skipped,
                "skipped:no_continue_template",
                1
            )]),
            CellStatus::Error
        );
        assert_eq!(
            aggregate_cell_status(&[
                outcome(Scenario::Basic, StepStatus::Pass, "ok", 1),
                outcome(Scenario::Tool, StepStatus::Cancelled, "cancelled", 1),
            ]),
            CellStatus::Cancelled
        );

        assert_eq!(
            build_cell_summary(&[outcome(
                Scenario::Tool,
                StepStatus::Fail,
                "answer_missing",
                2
            )]),
            "工具调用失败：回答中没有口令（2 次尝试）"
        );
        assert_eq!(
            build_cell_summary(&[outcome(
                Scenario::Basic,
                StepStatus::Error,
                "rate_limited",
                1
            )]),
            "基础对话无法判定：HTTP 429"
        );
    }

    #[test]
    fn public_view_filters_non_public_rows_and_columns() {
        let env = environment();
        let agent1 = agent(1);
        let mut private_agent = agent(2);
        private_agent.public = false;
        let provider1 = provider(1);
        let mut private_provider = provider(2);
        private_provider.public = false;
        let targets = vec![target(1), target(2)];
        let result = cell_result(1, CellStatus::Pass, NOW - 1000);

        let snapshot = build_matrix_snapshot(
            &env,
            &[agent1, private_agent],
            &[provider1, private_provider],
            &targets,
            &[result],
            &[],
            &Settings::default(),
            "router-1",
            NOW,
        );
        assert_eq!(snapshot.cells.len(), 4);

        let public = snapshot.to_public(&env, &Settings::default());
        assert_eq!(public.rows.len(), 1);
        assert_eq!(public.cols.len(), 1);
        assert_eq!(public.cells.len(), 1);
        assert_eq!(public.counts.pass, 1);
        assert_eq!(public.counts.total(), 1);
    }

    #[test]
    fn public_json_contains_only_whitelisted_fields() {
        let env = environment();
        let agent = agent(1);
        let provider = provider(1);
        let target = target(1);
        let mut result = cell_result(1, CellStatus::Partial, NOW - 1000);
        result.summary = "secret-stored-summary".to_string();
        let scenarios = vec![
            scenario_result(1, Scenario::Basic, StepStatus::Pass, "ok", 1),
            scenario_result(1, Scenario::Tool, StepStatus::Fail, "answer_missing", 2),
        ];
        let settings = Settings::default();

        let snapshot = build_matrix_snapshot(
            &env,
            std::slice::from_ref(&agent),
            std::slice::from_ref(&provider),
            std::slice::from_ref(&target),
            std::slice::from_ref(&result),
            &scenarios,
            &settings,
            "router-1",
            NOW,
        );
        let public = snapshot.to_public(&env, &settings);
        let json = serde_json::to_string(&public).unwrap();

        for forbidden in [
            "base_host",
            "share_id",
            "api_key",
            "baseHost",
            "shareId",
            "apiKey",
            "binarySha256",
            "routerAgentKey",
            "runId",
            "inputTokens",
            "outputTokens",
            "reconcileDetail",
            "artifactPath",
            "stdoutExcerpt",
            "stderrExcerpt",
            "secret-base-host",
            "secret-share-id",
            "target-secret-api-key",
            "secret-command",
            "secret-stdout",
            "secret-stderr",
            "secret-artifact",
            "secret-detail",
            "secret-notes",
            "secret-reconcile-detail",
            "secret-stored-summary",
            "secret-model-name",
        ] {
            assert!(
                !json.contains(forbidden),
                "public JSON leaked {forbidden}: {json}"
            );
        }
        assert!(json.contains("tokenswitch-validator/matrix@1"));
        assert!(json.contains("\"agents\""));
        assert!(json.contains("\"providers\""));
        assert!(json.contains("\"agentVersion\":\"1.2.3\""));
        assert!(json.contains("\"testedAt\":\"2027-01-15T07:59:59Z\""));
        assert!(json.contains("\"reconcileMatched\":true"));
        assert!(json.contains("\"scenarios\":{\"basic\":\"pass\",\"tool\":\"fail\"}"));
        assert!(json.contains("\"scenarioReasons\":{\"basic\":\"ok\",\"tool\":\"answer_missing\"}"));
        assert!(json.contains("工具调用失败：回答中没有口令（2 次尝试）"));

        let show_models = Settings {
            public_show_models: true,
            ..Settings::default()
        };
        let public_with_models = snapshot.to_public(&env, &show_models);
        let json_with_models = serde_json::to_string(&public_with_models).unwrap();
        assert!(json_with_models.contains("secret-model-name"));
    }

    #[test]
    fn unavailable_public_cell_does_not_publish_stale_historical_evidence() {
        let env = environment();
        let agent = agent(1);
        let provider = provider(1);
        let result = cell_result(1, CellStatus::Pass, NOW - 1000);
        let scenarios = vec![scenario_result(
            1,
            Scenario::Basic,
            StepStatus::Pass,
            "ok",
            1,
        )];
        let settings = Settings::default();

        // The target was removed after the result was recorded. The internal
        // snapshot retains the historical row, but the public cell is only
        // `not_configured`; it must not present that old evidence as current.
        let snapshot = build_matrix_snapshot(
            &env,
            std::slice::from_ref(&agent),
            std::slice::from_ref(&provider),
            &[],
            std::slice::from_ref(&result),
            &scenarios,
            &settings,
            "router-1",
            NOW,
        );
        assert_eq!(snapshot.cells[0].status, MatrixCellStatus::NotConfigured);
        assert!(snapshot.cells[0].result.is_some());

        let public = snapshot.to_public(&env, &settings);
        let public_cell = &public.cells[0];
        assert_eq!(public_cell.status, MatrixCellStatus::NotConfigured);
        assert!(public_cell.scenarios.is_empty());
        assert!(public_cell.agent_version.is_empty());
        assert!(public_cell.tested_at.is_none());
        assert!(!public_cell.reconcile_matched);
    }

    #[test]
    fn unknown_reason_code_is_not_a_public_free_text_channel() {
        assert!(is_public_reason_code("ok"));
        assert!(is_public_reason_code("http_500"));
        assert!(!is_public_reason_code("http_9999"));
        assert!(!is_public_reason_code("secret-stdout"));
    }
}
