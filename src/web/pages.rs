//! Read-mostly admin pages: dashboard, matrix, cell drawer, runs and audits
//! (PLAN §9.2/§9.3/§9.5 + the audit half of §9.6).

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

use super::{
    audit, duration_text, rel_time, render, status_class, status_icon, step_dot_class,
    step_status_class, ClientIp, FlashQuery, WebError, WebState, ASSET_VERSION,
};
use crate::models::{
    Agent, CellResult, CellStatus, Environment, Protocol, Provider, RunStatus, Scenario,
    StepStatus, Target, Trigger,
};
use crate::store;
use crate::util;

// ---------------------------------------------------------------------------
// Dashboard
// ---------------------------------------------------------------------------

/// `/admin` lands on the matrix: the dashboard page was removed and the
/// matrix is the operational home of the validator.
pub(crate) async fn admin_index() -> Response {
    Redirect::to("/admin/matrix").into_response()
}

// ---------------------------------------------------------------------------
// Matrix
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/matrix.html")]
struct MatrixPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    live: MatrixLive,
    resource_sync_enabled: bool,
    schedule_enabled: bool,
    schedule_time: String,
    version_check_mins: i64,
    auto_on_version: bool,
    retry_on_error: i64,
    retry_backoff_secs: i64,
    daily_budget: i64,
    stale_after_days: i64,
}

/// The regions of the matrix page that live refresh replaces: the toolbar
/// (filter counts), the automation switch and the grid itself. The scheduler
/// form deliberately lives outside so refreshes never clobber edits.
struct MatrixLive {
    env_slug: String,
    env_options: Vec<EnvOption>,
    filter: String,
    count_all: i64,
    count_problem: i64,
    count_notrun: i64,
    count_stale: i64,
    automation_enabled: bool,
    /// Non-empty while the runner has paused automatic scheduling (disk
    /// guard, budget…); rendered as a warning banner.
    pause_reason: String,
    cols: Vec<MatrixCol>,
    rows: Vec<MatrixRow>,
}

/// Fragment answer for live refresh requests (`X-TSV-Live: 1`): only the
/// live regions, without the layout shell or the scheduler form.
#[derive(Template)]
#[template(
    source = "{% include \"web/matrix_head.html\" %}{% include \"web/matrix_grid.html\" %}",
    ext = "html"
)]
struct MatrixFragment {
    live: MatrixLive,
}

/// Split the stored `schedule` spec into the checkbox + time-input pair the
/// form edits. Anything that is not `daily@HH:MM` reads as disabled.
fn schedule_form_parts(spec: &str) -> (bool, String) {
    match spec.strip_prefix("daily@") {
        Some(time) if time.len() == 5 => (true, time.to_string()),
        _ => (false, "03:00".to_string()),
    }
}

struct EnvOption {
    slug: String,
    name: String,
    current: bool,
}

struct MatrixCol {
    key: String,
    name: String,
    provider_type: String,
    target_ok: bool,
    protocols_text: String,
}

struct MatrixRow {
    machine: String,
    name: String,
    protocol_short: &'static str,
    version: String,
    cells: Vec<MatrixCell>,
}

struct MatrixCell {
    drawer_url: String,
    dim: bool,
    text_class: String,
    icon: &'static str,
    state_label: String,
    stale: bool,
    /// Newline-separated explanation of every staleness reason, rendered in
    /// the hover popup of the 过期 mark. Empty when fresh.
    stale_tip: String,
    regressed: bool,
    dots: Vec<ScenarioDot>,
    rel_time: String,
    aria: String,
    active: bool,
    can_run: bool,
    /// Whether this cell is the provider's own product CLI pairing. Only
    /// native cells participate in automatic scheduling at all.
    native: bool,
    auto_enabled: bool,
    /// "Agent × Provider", used for contextual control labels.
    cell_name: String,
    run_url: String,
    stop_url: String,
    auto_url: String,
}

struct ScenarioDot {
    class: &'static str,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MatrixQuery {
    env: Option<String>,
    filter: Option<String>,
    saved: Option<String>,
}

/// Everything the matrix grid needs, gathered inside one db snapshot.
struct MatrixData {
    contexts: std::collections::HashMap<(i64, i64), String>,
    machines: std::collections::HashMap<i64, String>,
    env: Environment,
    envs: Vec<Environment>,
    agents: Vec<Agent>,
    providers: Vec<Provider>,
    targets: Vec<Target>,
    cells: Vec<CellResult>,
    /// scenario status per (cell_result_id, scenario index)
    dots: std::collections::HashMap<i64, [Option<StepStatus>; 3]>,
    settings: crate::models::Settings,
    stale_after_days: i64,
    automation_enabled: bool,
    /// Explicit per-cell automation overrides keyed by `(agent_id,
    /// provider_id)`; cells without a row follow the native-pair default.
    auto_states: std::collections::HashMap<(i64, i64), bool>,
    /// Scheduler knobs rendered editable in the automation card.
    sched_resource_sync_enabled: bool,
    sched_schedule: String,
    sched_version_check_mins: i64,
    sched_auto_on_version: bool,
    sched_retry_on_error: i64,
    sched_retry_backoff_secs: i64,
    sched_daily_budget: i64,
    pause_reason: String,
}

fn run_context(context: &str, agent: &Agent, recommended: bool) -> String {
    use sha2::{Digest, Sha256};
    let binding = serde_json::to_vec(&(
        context,
        agent.id,
        &agent.last_version,
        &agent.last_binary_sha256,
        recommended,
    ))
    .expect("serializable run context");
    format!("{:x}", Sha256::digest(binding))
}

fn load_matrix_data(
    conn: &Connection,
    env_slug: Option<&str>,
) -> anyhow::Result<Option<MatrixData>> {
    let envs = store::list_environments(conn)?;
    if envs.is_empty() {
        return Ok(None);
    }
    let env = match env_slug {
        Some(slug) if !slug.is_empty() => match store::get_environment_by_slug(conn, slug)? {
            Some(e) => e,
            None => envs[0].clone(),
        },
        _ => envs[0].clone(),
    };
    let settings = store::load_settings(conn)?;
    let cells = store::conclusions(conn, env.id)?;

    // Scenario dots for every visible cell in one query.
    let mut dots: std::collections::HashMap<i64, [Option<StepStatus>; 3]> =
        std::collections::HashMap::new();
    if !cells.is_empty() {
        let ids: Vec<String> = cells.iter().map(|c| c.id.to_string()).collect();
        let sql = format!(
            "SELECT cell_result_id, scenario, status FROM scenario_results \
             WHERE cell_result_id IN ({})",
            ids.iter().map(|_| "?").collect::<Vec<_>>().join(",")
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = cells
            .iter()
            .map(|c| &c.id as &dyn rusqlite::types::ToSql)
            .collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (cell_id, scenario, status) = row?;
            if let Some(scenario) = Scenario::parse(&scenario) {
                let idx = match scenario {
                    Scenario::Basic => 0,
                    Scenario::Tool => 1,
                    Scenario::MultiTurn => 2,
                };
                dots.entry(cell_id).or_insert([None, None, None])[idx] =
                    Some(StepStatus::parse(&status));
            }
        }
    }

    let env_id = env.id;
    let machines = conn
        .prepare("SELECT agent_id,m.ip FROM agent_machines a JOIN machines m ON m.id=a.machine_id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let contexts = conn
        .prepare(
            "SELECT agent_id,provider_id,context FROM execution_contexts WHERE environment_id=?1",
        )?
        .query_map([env_id], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(MatrixData {
        contexts,
        machines,
        targets: store::list_targets_for_environment(conn, env.id)?,
        agents: store::list_agents(conn)?,
        providers: store::list_providers(conn)?,
        cells,
        env,
        envs,
        dots,
        automation_enabled: !settings.paused,
        auto_states: store::cell_auto_states(conn, env_id)?,
        stale_after_days: settings.stale_after_days,
        sched_resource_sync_enabled: settings.resource_sync_enabled,
        sched_schedule: settings.schedule.clone(),
        sched_version_check_mins: settings.version_check_interval_mins,
        sched_auto_on_version: settings.auto_run_on_version_change,
        sched_retry_on_error: settings.retry_on_error,
        sched_retry_backoff_secs: settings.retry_backoff_secs,
        sched_daily_budget: settings.daily_invocation_budget,
        pause_reason: store::get_setting(conn, "scheduler_pause_reason")?
            .unwrap_or_default()
            .trim()
            .to_string(),
        settings,
    }))
}

/// Per-cell display state, following §3.2 exactly: unconfigured beats
/// not-applicable beats run results, because that is the order in which the
/// prerequisites fail.
#[derive(Clone, Copy, PartialEq)]
enum CellVisual {
    Unconfigured,
    NotApplicable,
    NotRun,
    Status(CellStatus),
}

fn cell_visual(
    agent: &Agent,
    target: Option<&Target>,
    env: &Environment,
    latest: Option<&CellResult>,
) -> CellVisual {
    match crate::matrix::cell_availability(env, agent, target) {
        crate::matrix::CellAvailability::NotConfigured => return CellVisual::Unconfigured,
        crate::matrix::CellAvailability::NotApplicable => return CellVisual::NotApplicable,
        _ => {}
    }
    match latest {
        None => CellVisual::NotRun,
        Some(cell) => CellVisual::Status(cell.status),
    }
}

fn protocol_marks(protocols: &[Protocol]) -> String {
    protocols
        .iter()
        .map(|protocol| match protocol {
            Protocol::Messages => "M",
            Protocol::Responses => "R",
            Protocol::Chat => "C",
            Protocol::GenerateContent => "G",
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Human explanation for a cell that cannot run because the target does not
/// declare this agent's protocol surface (or a model for it).
fn not_applicable_detail(agent: &Agent, target: &Target) -> String {
    let exposed = if target.protocols.is_empty() {
        "未声明任何协议".to_string()
    } else {
        format!("只声明 {}", protocol_marks(&target.protocols))
    };
    if !target.serves(agent.protocol) {
        format!(
            "当前目标{}；{} 需要 {}。通常表示 Router Share 没有启用对应的 App Surface/协议绑定。",
            exposed,
            agent.name,
            agent.protocol.short()
        )
    } else {
        format!(
            "当前目标已声明 {}，但缺少该协议对应的请求模型。",
            agent.protocol.short()
        )
    }
}

pub(crate) async fn matrix(
    State(state): State<WebState>,
    Query(query): Query<MatrixQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, WebError> {
    let fragment = headers.get("x-tsv-live").is_some();
    let slug = query.env.clone();
    let data = state
        .app
        .db(move |conn| load_matrix_data(conn, slug.as_deref()))
        .await?;
    let Some(mut data) = data else {
        // No environments at all: render the empty-state page.
        let page = MatrixPage {
            nav: "matrix",
            asset_version: ASSET_VERSION,
            toast: if query.saved.is_some() {
                "已保存".to_string()
            } else {
                String::new()
            },
            live: MatrixLive {
                env_slug: String::new(),
                env_options: vec![],
                filter: "all".to_string(),
                count_all: 0,
                count_problem: 0,
                count_notrun: 0,
                count_stale: 0,
                automation_enabled: false,
                pause_reason: String::new(),
                cols: vec![],
                rows: vec![],
            },
            resource_sync_enabled: true,
            schedule_enabled: false,
            schedule_time: "03:00".to_string(),
            version_check_mins: 60,
            auto_on_version: false,
            retry_on_error: 1,
            retry_backoff_secs: 30,
            daily_budget: 400,
            stale_after_days: 60,
        };
        return Ok(render(&page)?.into_response());
    };

    let now = util::now_millis();
    // Keep stop controls reachable after an operator disables a row or column.
    let active = |a: i64, p: i64| {
        state
            .app
            .orchestrator
            .cell_is_active_or_queued(data.env.id, a, p)
    };
    data.agents
        .retain(|a| a.enabled || data.providers.iter().any(|p| active(a.id, p.id)));
    data.providers
        .retain(|p| p.enabled || data.agents.iter().any(|a| active(a.id, p.id)));
    let filter = query.filter.clone().unwrap_or_else(|| "all".to_string());

    let cols: Vec<MatrixCol> = data
        .providers
        .iter()
        .map(|p| {
            let target = data.targets.iter().find(|t| t.provider_id == p.id);
            let target_ok = target
                .map(|t| {
                    !t.effective_base_url(&data.env).is_empty()
                        && !t.effective_api_key(&data.env).is_empty()
                })
                .unwrap_or(false);
            let protocols_text = target
                .map(|t| {
                    if t.protocols.is_empty() {
                        "未勾选协议".to_string()
                    } else {
                        protocol_marks(&t.protocols)
                    }
                })
                .unwrap_or_default();
            MatrixCol {
                key: p.key.clone(),
                name: p.name.clone(),
                provider_type: p.provider_type.clone(),
                target_ok,
                protocols_text,
            }
        })
        .collect();

    let mut count_all = 0i64;
    let mut count_problem = 0i64;
    let mut count_notrun = 0i64;
    let mut count_stale = 0i64;

    let mut histories = std::collections::HashMap::<_, Vec<_>>::new();
    for c in &data.cells {
        histories
            .entry((c.agent_id, c.provider_id))
            .or_default()
            .push(c);
    }
    let mut rows = Vec::new();
    for agent in &data.agents {
        let mut cells = Vec::new();
        for provider in &data.providers {
            let target = data.targets.iter().find(|t| t.provider_id == provider.id);
            let history = histories
                .get(&(agent.id, provider.id))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let latest = history.first().copied();
            let visual = cell_visual(agent, target, &data.env, latest);

            let stale_reasons = match (visual, latest) {
                (CellVisual::Status(_), Some(cell)) => {
                    crate::matrix::staleness_reasons(cell, agent, &data.settings, "", now)
                }
                _ => Vec::new(),
            };
            let stale = !stale_reasons.is_empty();
            let stale_tip = stale_reasons
                .iter()
                .map(|reason| match reason {
                    crate::matrix::StaleReason::Age { limit_days, .. } => {
                        format!("超过 {limit_days} 天未复测")
                    }
                    crate::matrix::StaleReason::AgentVersion { tested, current } => format!(
                        "CLI 版本已变化：{} → {}",
                        if tested.is_empty() { "未知" } else { tested },
                        if current.is_empty() {
                            "未知"
                        } else {
                            current
                        }
                    ),
                    crate::matrix::StaleReason::RouterVersion { tested, current } => format!(
                        "Router 版本已变化：{} → {}",
                        if tested.is_empty() { "未知" } else { tested },
                        if current.is_empty() {
                            "未知"
                        } else {
                            current
                        }
                    ),
                })
                .collect::<Vec<_>>()
                .join("\n");

            count_all += 1;
            let problem = matches!(
                visual,
                CellVisual::Status(CellStatus::Fail)
                    | CellVisual::Status(CellStatus::Partial)
                    | CellVisual::Status(CellStatus::Error)
            );
            if problem {
                count_problem += 1;
            }
            if visual == CellVisual::NotRun {
                count_notrun += 1;
            }
            if stale {
                count_stale += 1;
            }

            let regressed = matches!(visual, CellVisual::Status(_))
                && crate::matrix::regression_in_refs(history);
            let dim = match filter.as_str() {
                "missing" => visual != CellVisual::Unconfigured,
                "regressed" => !regressed,
                "running" => !state.app.orchestrator.cell_is_active_or_queued(
                    data.env.id,
                    agent.id,
                    provider.id,
                ),
                "problem" => !problem,
                "notrun" => visual != CellVisual::NotRun,
                "stale" => !stale,
                _ => false,
            };

            let (mut text_class, mut icon, mut state_label) = match visual {
                CellVisual::Unconfigured => ("tx-muted", "—", "未配置".to_string()),
                CellVisual::NotApplicable => {
                    ("tx-muted", "▨", format!("无 {}", agent.protocol.short()))
                }
                CellVisual::NotRun => ("tx-muted", "┆", "未运行".to_string()),
                CellVisual::Status(status) => {
                    let class = match status {
                        CellStatus::Pass => "tx-pass",
                        CellStatus::Partial => "tx-partial",
                        CellStatus::Fail => "tx-fail",
                        CellStatus::Error => "tx-error",
                        CellStatus::Running => "tx-running",
                        _ => "tx-muted",
                    };
                    (class, status_icon(status), status.label().to_string())
                }
            };

            let latest = latest.filter(|_| matches!(visual, CellVisual::Status(_)));
            let dots = match latest {
                Some(cell) => {
                    let states = data
                        .dots
                        .get(&cell.id)
                        .copied()
                        .unwrap_or([None, None, None]);
                    states
                        .iter()
                        .map(|s| ScenarioDot {
                            class: s.map(step_dot_class).unwrap_or("dot-none"),
                        })
                        .collect()
                }
                None => vec![
                    ScenarioDot { class: "dot-none" },
                    ScenarioDot { class: "dot-none" },
                    ScenarioDot { class: "dot-none" },
                ],
            };

            let rel = latest
                .and_then(|c| c.finished_at.or(Some(c.created_at)))
                .map(|ts| rel_time(ts, now))
                .unwrap_or_default();

            let drawer_url = format!(
                "/admin/cells/{}/{}/{}",
                data.env.slug, agent.key, provider.key
            );
            let native = crate::matrix::is_native_pair(agent, provider);

            let base_url = format!(
                "/admin/cells/{}/{}/{}",
                data.env.slug, agent.key, provider.key
            );
            let running =
                state
                    .app
                    .orchestrator
                    .cell_is_running(data.env.id, agent.id, provider.id);
            let queued = state
                .app
                .orchestrator
                .cell_is_queued(data.env.id, agent.id, provider.id);
            let active =
                running || queued || latest.map(|cell| cell.status.is_active()).unwrap_or(false);
            if running || queued {
                text_class = "tx-running";
                icon = if running { "●" } else { "·" };
                state_label = if running {
                    "运行中".to_string()
                } else {
                    "排队中".to_string()
                };
            }
            let mut aria = format!("{} × {}：{}", agent.name, provider.name, state_label);
            if !rel.is_empty() {
                aria.push_str(&format!("，{rel}"));
            }
            if stale {
                aria.push_str("，已过期");
                if !stale_tip.is_empty() {
                    aria.push_str(&format!("（{}）", stale_tip.replace('\n', "；")));
                }
            }
            if !native {
                aria.push_str("，非原生组合仅手工启动");
            }
            if let Some(outcomes) = latest.and_then(|result| data.dots.get(&result.id)) {
                for (name, value) in ["基础对话", "工具调用", "多轮续聊"].iter().zip(outcomes)
                {
                    aria.push_str(&format!(
                        "，{name}{}",
                        value.map(|s| s.label()).unwrap_or("未运行")
                    ));
                }
            }
            let cell_name = format!("{} × {}", agent.name, provider.name);
            cells.push(MatrixCell {
                drawer_url,
                dim,
                text_class: text_class.to_string(),
                icon,
                state_label,
                stale,
                stale_tip,
                regressed,
                dots,
                rel_time: rel,
                aria,
                active,
                can_run: agent.enabled
                    && provider.enabled
                    && data.env.allow_inference
                    && matches!(visual, CellVisual::NotRun | CellVisual::Status(_)),
                native,
                auto_enabled: native
                    && data.auto_states.get(&(agent.id, provider.id)) != Some(&false),
                cell_name,
                run_url: format!(
                    "{base_url}/run?context={}",
                    data.contexts
                        .get(&(agent.id, provider.id))
                        .map(|c| run_context(c, agent, false))
                        .unwrap_or_default()
                ),
                stop_url: format!("{base_url}/stop"),
                auto_url: format!("{base_url}/auto"),
            });
        }
        rows.push(MatrixRow {
            machine: data
                .machines
                .get(&agent.id)
                .cloned()
                .unwrap_or_else(|| "本机".into()),
            name: agent.name.clone(),
            protocol_short: agent.protocol.short(),
            version: agent.last_version.clone(),
            cells,
        });
    }

    let live = MatrixLive {
        env_slug: data.env.slug.clone(),
        env_options: data
            .envs
            .iter()
            .map(|e| EnvOption {
                slug: e.slug.clone(),
                name: e.name.clone(),
                current: e.id == data.env.id,
            })
            .collect(),
        filter,
        count_all,
        count_problem,
        count_notrun,
        count_stale,
        automation_enabled: data.automation_enabled,
        pause_reason: data.pause_reason.clone(),
        cols,
        rows,
    };
    if fragment {
        let mut response = render(&MatrixFragment { live })?.into_response();
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        return Ok(response);
    }
    let page = MatrixPage {
        nav: "matrix",
        asset_version: ASSET_VERSION,
        toast: if query.saved.is_some() {
            "已保存".to_string()
        } else {
            String::new()
        },
        live,
        resource_sync_enabled: data.sched_resource_sync_enabled,
        schedule_enabled: schedule_form_parts(&data.sched_schedule).0,
        schedule_time: schedule_form_parts(&data.sched_schedule).1,
        version_check_mins: data.sched_version_check_mins,
        auto_on_version: data.sched_auto_on_version,
        retry_on_error: data.sched_retry_on_error,
        retry_backoff_secs: data.sched_retry_backoff_secs,
        daily_budget: data.sched_daily_budget,
        stale_after_days: data.stale_after_days,
    };
    Ok(render(&page)?.into_response())
}

// ---------------------------------------------------------------------------
// Cell drawer (htmx fragment)
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/cell_drawer.html")]
struct CellDrawer {
    historical: bool,
    context: String,
    host: String,
    active: bool,
    can_run: bool,
    has_result: bool,
    blocked: String,
    share_id: String,
    zen_cli: bool,
    recommended: bool,
    mode_link: String,
    mode_status: String,
    version: i64,
    env_slug: String,
    agent_key: String,
    provider_key: String,
    title: String,
    state_class: String,
    state_label: String,
    rel_time: String,
    run_text: String,
    summary: String,
    agent_text: String,
    provider_text: String,
    model_text: String,
    reconcile_text: String,
    review_link: String,
    review_text: String,
    scenarios: Vec<DrawerScenario>,
    history: Vec<(i64, String)>,
}

struct DrawerScenario {
    state_class: &'static str,
    icon: &'static str,
    label: String,
    duration_text: String,
    detail_text: String,
}

#[derive(Deserialize, Default)]
pub(crate) struct ConnectionQuery {
    context: Option<String>,
    #[serde(default)]
    recommended: bool,
    #[serde(default)]
    review: bool,
    run: Option<i64>,
}

struct DrawerEvidence {
    detail: String,
    terminal: Option<crate::runner::parse::TerminalError>,
    confirmed: Option<u16>,
}

fn drawer_diagnostics(
    row: &rusqlite::Row<'_>,
    version: i64,
    protocol: &str,
    review: Option<&mut crate::reconcile::ReconcileJob>,
) -> rusqlite::Result<DrawerEvidence> {
    let mut detail = row.get::<_, String>("detail")?;
    let status = row.get::<_, Option<u16>>("router_http_status")?;
    let terminal = if version == 1 || status.is_some() {
        let format = match protocol {
            "responses" => "codex_jsonl",
            "messages" => "claude_stream_json",
            _ => "",
        };
        let excerpt = row.get::<_, String>("stdout_excerpt")?;
        let terminal = crate::runner::parse::parse_output(format, &excerpt).terminal_error;
        if let (Some(job), Some(id)) = (
            review,
            terminal.as_ref().and_then(|e| e.request_id.as_ref()),
        ) {
            if let Some(end) = row.get::<_, Option<i64>>("scenario_end")? {
                job.add_anchor(id.clone(), (row.get("created_at")?, end));
            }
        }
        terminal
    } else {
        None
    };
    if version >= 2 {
        let warnings = row.get::<_, i64>("warning_count")?;
        let metadata = row.get::<_, i64>("metadata_warning_count")?;
        let attempts = row.get::<_, i64>("attempts")?;
        let processes = row.get::<_, i64>("process_count")?;
        if !detail.is_empty() {
            detail.push_str(" · ");
        }
        detail.push_str(&format!("尝试 {attempts} 次，启动 {processes} 个进程"));
        if warnings > 0 {
            detail.push_str(&format!("，{warnings} 条 CLI 预警"));
        }
        if metadata > 0 {
            detail.push_str(&format!("（模型元数据回退 {metadata} 次）"));
        }
    }
    Ok(DrawerEvidence {
        detail,
        terminal,
        confirmed: status,
    })
}

async fn review_router_logs(
    job: &crate::reconcile::ReconcileJob,
    base_host: &str,
) -> anyhow::Result<(
    crate::reconcile::ReconcileVerdict,
    Vec<crate::reconcile::Confirmation>,
)> {
    let router = reqwest::Url::parse(&job.router_url)?;
    anyhow::ensure!(
        router.scheme() == "https"
            && router
                .domain()
                .is_some_and(|domain| base_host.ends_with(&format!(".{domain}"))),
        "historical Share host does not match the current Router"
    );
    let client = crate::reconcile::log_client()?;
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::reconcile::review_logs(&client, job),
    )
    .await?
}

pub(crate) async fn cell_drawer(
    State(state): State<WebState>,
    Query(query): Query<ConnectionQuery>,
    Path((env_slug, agent_key, provider_key)): Path<(String, String, String)>,
) -> Result<Response, WebError> {
    struct Data {
        context: String,
        host: String,
        agent: Agent,
        provider: Provider,
        env: Environment,
        target: Option<Target>,
        latest: Option<CellResult>,
        version: i64,
        other_status: String,
        review_job: Option<crate::reconcile::ReconcileJob>,
        scenarios: Vec<(String, String, String, Option<i64>, DrawerEvidence)>,
        history: Vec<(i64, String)>,
    }
    let mode = if query.recommended {
        "recommended"
    } else {
        "default"
    };
    let recommended = query.recommended;
    let review = query.review && query.run.is_some() && !recommended;
    let env_slug_outer = env_slug.clone();
    let agent_key_outer = agent_key.clone();
    let provider_key_outer = provider_key.clone();
    let data = state
        .app
        .db(move |conn| {
            let env = store::get_environment_by_slug(conn, &env_slug)?
                .ok_or_else(|| anyhow::anyhow!("no such environment"))?;
            let agents = store::list_agents(conn)?;
            let agent = agents
                .into_iter()
                .find(|a| a.key == agent_key)
                .ok_or_else(|| anyhow::anyhow!("no such agent"))?;
            let providers = store::list_providers(conn)?;
            let provider = providers
                .into_iter()
                .find(|p| p.key == provider_key)
                .ok_or_else(|| anyhow::anyhow!("no such provider"))?;
            let target = store::get_target_by_pair(conn, provider.id, env.id)?;
            let latest = store::cell_result_in_mode(conn, env.id, agent.id, provider.id, mode, query.run)?;
            let host=if query.run.is_some(){
                let cell=latest.as_ref().ok_or_else(||anyhow::anyhow!("历史记录不存在"))?;
                conn.query_row("SELECT coalesce(nullif(tested_host,''),'未记录') FROM cell_results WHERE id=?1",[cell.id],|r|r.get(0))?
            }else{store::machine_for_agent(conn,agent.id)?.map(|m|format!("{}@{}:{}",m.ssh_user,m.ip,m.ssh_port)).unwrap_or_else(||"本机".to_owned())};
            let context=run_context(&store::execution_context(conn,env.id,agent.id,provider.id)?,&agent,recommended);
            let other_status = if provider.provider_type == "opencode_zen" {
                let other = if recommended { "default" } else { "recommended" };
                store::cell_result_in_mode(conn, env.id, agent.id, provider.id, other, None)?
                    .map(|r| format!("#{} · {}", r.run_id, r.status.label()))
                    .unwrap_or_else(|| "未运行".into())
            } else {
                String::new()
            };
            let mut version = 0;
            let mut scenarios = Vec::new();
            let mut review_job = None;
            if let Some(cell) = &latest {
                version = conn.query_row("SELECT judgement_version FROM cell_results WHERE id=?1", [cell.id], |r| r.get(0))?;
                if review && version == 1 && provider.provider_type == "opencode_zen"
                    && matches!(agent.router_agent_key.as_str(), "codex" | "claude-code") {
                    review_job = crate::reconcile::historical_job(conn, cell.id)?;
                }
                let mut stmt = conn.prepare(
                    "SELECT scenario, status, reason_code, duration_ms, detail, stdout_excerpt,
                            created_at, COALESCE(finished_at, created_at + duration_ms) AS scenario_end,
                            attempts, process_count, warning_count, router_http_status, metadata_warning_count
                     FROM scenario_results WHERE cell_result_id = ?1 ORDER BY id",
                )?;
                let rows = stmt.query_map([cell.id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<i64>>(3)?, drawer_diagnostics(row, version, &cell.protocol, review_job.as_mut())?))
                })?;
                for row in rows {
                    scenarios.push(row?);
                }
            }

            let mut stmt = conn.prepare(
                "SELECT run_id,status,created_at FROM cell_results \
                 WHERE environment_id = ?1 AND agent_id = ?2 AND provider_id = ?3 AND cli_mode=?4 \
                 ORDER BY id DESC LIMIT 20",
            )?;
            let rows = stmt.query_map(rusqlite::params![env.id, agent.id, provider.id, mode], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?,row.get::<_,i64>(2)?)))?;
            let mut history = Vec::new();
            for row in rows {
                let (id,status,at)=row?; history.push((id,format!("{} · {}",util::format_time(at,0),CellStatus::parse(&status).label())));
            }

            Ok::<_, anyhow::Error>(Data {context,host,
                agent,
                provider,
                env,
                target,
                latest,
                version,
                other_status,
                review_job,
                scenarios,
                history,
            })
        })
        .await
        .map_err(|e| WebError::not_found(format!("格子不存在：{e}")))?;

    let now = util::now_millis();
    let historical = query.run.is_some();
    let visual = if historical {
        CellVisual::Status(data.latest.as_ref().unwrap().status)
    } else {
        cell_visual(
            &data.agent,
            data.target.as_ref(),
            &data.env,
            data.latest.as_ref(),
        )
    };
    let (state_class, state_label) = match visual {
        CellVisual::Unconfigured => ("st-none".to_string(), "未配置".to_string()),
        CellVisual::NotApplicable => ("st-na".to_string(), "不适用".to_string()),
        CellVisual::NotRun => ("st-none".to_string(), "未运行".to_string()),
        CellVisual::Status(status) => {
            (status_class(status).to_string(), status.label().to_string())
        }
    };

    let mut review_text = String::new();
    let mut confirmations = Vec::new();
    if review && data.version == 1 {
        review_text = "未能核对当前 Router 日志，保留原始判定。".to_string();
        if let (Some(job), Some(cell)) = (&data.review_job, &data.latest) {
            if let Ok((verdict, confirmed)) = review_router_logs(job, &cell.base_host).await {
                review_text = match verdict {
                    crate::reconcile::ReconcileVerdict::Matched { request_count } => {
                        format!("只读复核匹配 {request_count} 次生成请求，含失败请求。")
                    }
                    _ => "Router 日志缺失、冲突或不完整，无法确认请求次数。".into(),
                };
                for hint in confirmed.iter().filter_map(|receipt| receipt.hint) {
                    if !review_text.contains(hint) {
                        review_text.push_str(hint);
                    }
                }
                confirmations = confirmed;
            }
        }
    }
    let scenarios = data
        .scenarios
        .into_iter()
        .map(|(scenario, status, reason, duration_ms, evidence)| {
            let status = StepStatus::parse(&status);
            let scenario_label = Scenario::parse(&scenario)
                .map(|s| s.label())
                .unwrap_or(scenario.as_str());
            let mut detail = evidence.detail;
            if let Some(error) = evidence.terminal {
                let confirmed = evidence.confirmed.or_else(|| {
                    let id = error.request_id.as_ref()?;
                    confirmations
                        .iter()
                        .find(|receipt| &receipt.request_id == id)
                        .map(|receipt| receipt.status)
                });
                let preview = crate::runner::orchestrator::preview_failure(error, confirmed);
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str(&format!("只读复核 v2 · {preview}"));
            }
            let detail_text = if reason.is_empty() {
                detail
            } else if detail.is_empty() {
                reason
            } else {
                format!("{} · {}", reason, detail)
            };
            DrawerScenario {
                state_class: step_status_class(status),
                icon: match status {
                    StepStatus::Pass => "✓",
                    StepStatus::Fail => "✕",
                    StepStatus::Error => "?",
                    StepStatus::Skipped => "—",
                    StepStatus::Cancelled => "⊘",
                },
                label: format!("{} {}", scenario_label, status.label()),
                duration_text: duration_text(duration_ms),
                detail_text,
            }
        })
        .collect();

    let history = data.history;
    let agent_text = {
        let mut text = data.agent.name.clone();
        if let Some(cell) = &data.latest {
            if !cell.agent_version.is_empty() {
                text = format!(
                    "{} {}（sha256 {}…）",
                    data.agent.name,
                    cell.agent_version,
                    &cell.binary_sha256.chars().take(4).collect::<String>()
                );
            }
        } else if !data.agent.last_version.is_empty() {
            text = format!("{} {}", data.agent.name, data.agent.last_version);
        }
        if historical {
            format!("{} · {}", text, data.latest.as_ref().unwrap().protocol)
        } else {
            format!("{} · {}", text, data.agent.protocol.short())
        }
    };

    let provider_text = format!("{} · {}", data.provider.name, data.provider.provider_type);

    let model_text = data
        .latest
        .as_ref()
        .map(|cell| cell.model.clone())
        .or_else(|| {
            data.target
                .as_ref()
                .map(|t| t.model_for(data.agent.protocol).to_string())
        })
        .unwrap_or_default();

    let reconcile_text = data
        .latest
        .as_ref()
        .and_then(|c| c.reconcile_status)
        .map(|r| {
            let detail = data
                .latest
                .as_ref()
                .map(|c| c.reconcile_detail.as_str())
                .unwrap_or_default();
            if detail.is_empty() {
                r.label().to_owned()
            } else {
                format!("{} · {detail}", r.label())
            }
        })
        .unwrap_or_default();

    let runnable = crate::matrix::cell_availability(&data.env, &data.agent, data.target.as_ref())
        .is_runnable();
    let tpl = CellDrawer {historical,context:data.context,host:data.host,
        active:state.app.orchestrator.cell_is_active_or_queued(data.env.id,data.agent.id,data.provider.id),
        can_run:data.env.allow_inference && runnable && data.agent.enabled && data.provider.enabled,
        has_result:data.latest.is_some(),
        blocked: if !data.env.allow_inference {"在 Router 设置中允许推理"}else if data.target.is_none(){"选择测试目标"}else{"检查目标协议、模型和启用状态"}.into(),
        share_id:data.latest.as_ref().map(|c|c.share_id.clone()).or_else(||data.target.as_ref().map(|t|t.share_id.clone())).unwrap_or_default(),
        review_text,
        review_link: data.latest.as_ref()
            .filter(|c| data.version == 1 && !c.share_id.is_empty() && c.finished_at.is_some())
            .map(|c| format!("/admin/cells/{env_slug_outer}/{agent_key_outer}/{provider_key_outer}?run={}&review=true", c.run_id))
            .unwrap_or_default(),
        zen_cli: data.provider.provider_type == "opencode_zen"
            && matches!(
                data.agent.router_agent_key.as_str(),
                "codex" | "claude-code"
            ),
        recommended,
        mode_status: data.other_status,
        mode_link: format!(
            "/admin/cells/{env_slug_outer}/{agent_key_outer}/{provider_key_outer}?recommended={}",
            !recommended
        ),
        version: data.version,
        env_slug: env_slug_outer,
        agent_key: agent_key_outer,
        provider_key: provider_key_outer,
        title: format!("{} × {}", data.agent.name, data.provider.name),
        state_class,
        state_label,
        rel_time: data
            .latest
            .as_ref()
            .and_then(|c| c.finished_at.or(Some(c.created_at)))
            .map(|ts| rel_time(ts, now))
            .unwrap_or_default(),
        run_text: data
            .latest
            .as_ref()
            .map(|c| format!("运行 #{}", c.run_id))
            .unwrap_or_default(),
        summary: if visual == CellVisual::NotApplicable {
            data.target
                .as_ref()
                .map(|target| not_applicable_detail(&data.agent, target))
                .unwrap_or_default()
        } else {
            data.latest.as_ref().map(|c| c.summary.clone()).unwrap_or_default()
        },
        agent_text,
        provider_text,
        model_text,
        reconcile_text,
        scenarios,
        history,
    };
    Ok(render(&tpl)?.into_response())
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/runs.html")]
struct RunsPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    page: u32,
    more: bool,
    search: String,
    encoded: String,
    runs: Vec<RunRow>,
    audit_entries: Vec<AuditRow>,
}

struct AuditRow {
    time_text: String,
    actor_ip: String,
    action: String,
    action_class: &'static str,
    detail: String,
}

struct RunRow {
    id: i64,
    env_name: String,
    scope: String,
    scenarios: String,
    trigger_label: &'static str,
    status_class: &'static str,
    status_label: &'static str,
    progress: String,
    pass_count: i64,
    partial_count: i64,
    fail_count: i64,
    error_count: i64,
    created_text: String,
    duration_text: String,
}

struct RunRowRaw {
    run: crate::models::Run,
    env_name: String,
    pass_count: i64,
    partial_count: i64,
    fail_count: i64,
    error_count: i64,
}

fn load_runs(
    conn: &Connection,
    limit: i64,
    offset: i64,
    search: &str,
) -> anyhow::Result<Vec<RunRowRaw>> {
    let mut stmt = conn.prepare(
        "SELECT r.id, r.environment_id, r.scope, r.scenarios, r.trigger, r.status, r.total,
                r.completed, r.router_version, r.note, r.created_at, r.started_at, r.finished_at,
                e.name
         FROM runs r JOIN environments e ON e.id = r.environment_id
         WHERE ?3='' OR instr(lower(e.name||' '||r.scope||' '||r.trigger||' '||r.status||' '||datetime(r.created_at/1000,'unixepoch')),lower(?3))>0
         OR EXISTS (SELECT 1 FROM cell_results c LEFT JOIN scenario_results s ON s.cell_result_id=c.id WHERE c.run_id=r.id AND instr(lower(c.status||' '||c.tested_agent_key||' '||c.tested_family||' '||c.share_id||' '||c.model||' '||c.reconcile_status||' '||coalesce(s.reason_code,'')),lower(?3))>0)
         ORDER BY r.id DESC LIMIT ?1 OFFSET ?2",
    )?;
    let rows = stmt.query_map(rusqlite::params![limit, offset, search], |row| {
        Ok((
            crate::models::Run {
                id: row.get(0)?,
                environment_id: row.get(1)?,
                scope: row.get(2)?,
                scenarios: row.get(3)?,
                trigger: Trigger::parse(&row.get::<_, String>(4)?),
                status: RunStatus::parse(&row.get::<_, String>(5)?),
                total: row.get(6)?,
                completed: row.get(7)?,
                router_version: row.get(8)?,
                note: row.get(9)?,
                created_at: row.get(10)?,
                started_at: row.get(11)?,
                finished_at: row.get(12)?,
            },
            row.get::<_, String>(13)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (run, env_name) = row?;
        let mut counts = std::collections::HashMap::new();
        let mut cstmt = conn.prepare(
            "SELECT status, COUNT(*) FROM cell_results WHERE run_id = ?1 GROUP BY status",
        )?;
        let crows = cstmt.query_map([run.id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for c in crows {
            let (status, n) = c?;
            counts.insert(status, n);
        }
        out.push(RunRowRaw {
            run,
            env_name,
            pass_count: counts.get("pass").copied().unwrap_or(0),
            partial_count: counts.get("partial").copied().unwrap_or(0),
            fail_count: counts.get("fail").copied().unwrap_or(0),
            error_count: counts.get("error").copied().unwrap_or(0),
        });
    }
    Ok(out)
}

fn run_status_class(status: RunStatus) -> (&'static str, &'static str) {
    match status {
        RunStatus::Done => ("st-pass", "已完成"),
        RunStatus::Running => ("st-running", "运行中"),
        RunStatus::Queued => ("st-muted", "排队中"),
        RunStatus::Cancelled => ("st-error", "已取消"),
    }
}

fn scenario_short_list(csv: &str) -> String {
    let scenarios = Scenario::list_from_csv(csv);
    if scenarios.is_empty() {
        return csv.to_string();
    }
    scenarios
        .iter()
        .map(|s| match s {
            Scenario::Basic => "基础",
            Scenario::Tool => "工具",
            Scenario::MultiTurn => "多轮",
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn load_audit_entries(
    conn: &Connection,
    tz: i64,
    limit: i64,
    offset: i64,
    search: &str,
) -> anyhow::Result<Vec<AuditRow>> {
    let mut stmt = conn.prepare(
        "SELECT at, actor_ip, action, detail FROM audit_log WHERE instr(lower(action||detail),lower(?3))>0 ORDER BY id DESC LIMIT ?1 OFFSET ?2",
    )?;
    let rows = stmt.query_map(rusqlite::params![limit, offset, search], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (at, actor_ip, action, detail) = row?;
        let action_class = if action.contains("failed") || action.contains("throttled") {
            "st-fail"
        } else if action.contains("success") || action.contains("bound") {
            "st-pass"
        } else if action.contains("delete") {
            "st-partial"
        } else {
            "st-muted"
        };
        out.push(AuditRow {
            time_text: util::format_time(at, tz),
            actor_ip,
            action,
            action_class,
            detail,
        });
    }
    Ok(out)
}

pub(crate) async fn runs(
    State(state): State<WebState>,
    Query(flash): Query<FlashQuery>,
) -> Result<Response, WebError> {
    let page = flash.page.unwrap_or(1).clamp(1, 1000000);
    let offset = i64::from(page - 1) * 50;
    let search = flash.q.clone().unwrap_or_default();
    let filter = search.clone();
    let (mut rows, mut audit_entries, tz) = state
        .app
        .db(move |conn| {
            let tz = store::load_settings(conn)?.display_utc_offset_minutes;
            Ok((
                load_runs(conn, 51, offset, &filter)?,
                load_audit_entries(conn, tz, 51, offset, &filter)?,
                tz,
            ))
        })
        .await?;

    let now = util::now_millis();
    let more = rows.len() > 50 || audit_entries.len() > 50;
    rows.truncate(50);
    audit_entries.truncate(50);
    let runs = rows
        .into_iter()
        .map(|r| {
            let (status_class, status_label) = run_status_class(r.run.status);
            let duration = match (r.run.started_at, r.run.finished_at) {
                (Some(s), Some(f)) => duration_text(Some(f - s)),
                (Some(s), None) if r.run.status.is_active() => {
                    format!("{}…", duration_text(Some(now - s)))
                }
                _ => String::new(),
            };
            RunRow {
                id: r.run.id,
                env_name: r.env_name,
                scope: r.run.scope.clone(),
                scenarios: scenario_short_list(&r.run.scenarios),
                trigger_label: r.run.trigger.label(),
                status_class,
                status_label,
                progress: format!("{}/{}", r.run.completed, r.run.total),
                pass_count: r.pass_count,
                partial_count: r.partial_count,
                fail_count: r.fail_count,
                error_count: r.error_count,
                created_text: util::format_time(r.run.created_at, tz),
                duration_text: duration,
            }
        })
        .collect();

    let page = RunsPage {
        page,
        more,
        encoded: url::form_urlencoded::byte_serialize(search.as_bytes()).collect(),
        search,
        nav: "runs",
        asset_version: ASSET_VERSION,
        toast: flash.toast("已保存"),
        runs,
        audit_entries,
    };
    Ok(render(&page)?.into_response())
}

// ---------------------------------------------------------------------------
// Run detail
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/run_detail.html")]
struct RunDetailPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    run_id: i64,
    env_name: String,
    scope: String,
    scenarios: String,
    trigger_label: &'static str,
    status_class: &'static str,
    status_label: &'static str,
    progress: String,
    router_version: String,
    created_text: String,
    duration_text: String,
    note: String,
    cells: Vec<RunCellRow>,
}

struct RunCellRow {
    drawer_url: String,
    agent_name: String,
    provider_name: String,
    status_class: &'static str,
    status_label: &'static str,
    summary: String,
    agent_version: String,
    reconcile_label: String,
    duration_text: String,
}

pub(crate) async fn run_detail(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    struct Data {
        run: crate::models::Run,
        env_name: String,
        cells: Vec<(CellResult, String, String, String)>,
        tz: i64,
    }
    let data = state
        .app
        .db(move |conn| {
            let row = conn
                .query_row(
                    "SELECT r.id, r.environment_id, r.scope, r.scenarios, r.trigger, r.status,
                            r.total, r.completed, r.router_version, r.note, r.created_at,
                            r.started_at, r.finished_at, e.name
                     FROM runs r JOIN environments e ON e.id = r.environment_id
                     WHERE r.id = ?1",
                    [id],
                    |row| {
                        Ok((
                            crate::models::Run {
                                id: row.get(0)?,
                                environment_id: row.get(1)?,
                                scope: row.get(2)?,
                                scenarios: row.get(3)?,
                                trigger: Trigger::parse(&row.get::<_, String>(4)?),
                                status: RunStatus::parse(&row.get::<_, String>(5)?),
                                total: row.get(6)?,
                                completed: row.get(7)?,
                                router_version: row.get(8)?,
                                note: row.get(9)?,
                                created_at: row.get(10)?,
                                started_at: row.get(11)?,
                                finished_at: row.get(12)?,
                            },
                            row.get::<_, String>(13)?,
                        ))
                    },
                )
                .optional()?;
            let Some((run, env_name)) = row else {
                return Ok(None);
            };
            let mut stmt = conn.prepare(
                "SELECT c.id, c.status, c.summary, c.agent_version, c.reconcile_status,
                        c.duration_ms, a.name, p.name, e.slug, a.key, p.key, c.cli_mode,
                 CASE WHEN c.execution_context='' THEN '旧记录，配置未知' WHEN EXISTS(SELECT 1 FROM current_results x WHERE x.id=c.id) THEN '当前配置' ELSE '配置已变' END
                 FROM cell_results c
                 JOIN environments e ON e.id = c.environment_id
                 JOIN agents a ON a.id = c.agent_id
                 JOIN providers p ON p.id = c.provider_id
                 WHERE c.run_id = ?1
                 ORDER BY a.sort_order, a.id, p.sort_order, p.id",
            )?;
            let rows = stmt.query_map([run.id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, String>(6)?,
                    format!("{} · {}",row.get::<_, String>(7)?,row.get::<_,String>(12)?),
                    format!(
                        "/admin/cells/{}/{}/{}?run={}&recommended={}",
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                        row.get::<_, String>(10)?,
                        run.id,
                        row.get::<_, String>(11)? == "recommended"
                    ),
                ))
            })?;
            let mut cells = Vec::new();
            for row in rows {
                let (cell_id, status, summary, version, reconcile, duration, an, pn, drawer_url) =
                    row?;
                cells.push((
                    CellResult {
                        id: cell_id,
                        run_id: run.id,
                        environment_id: run.environment_id,
                        agent_id: 0,
                        provider_id: 0,
                        status: CellStatus::parse(&status),
                        summary,
                        agent_version: version,
                        binary_sha256: String::new(),
                        protocol: String::new(),
                        model: String::new(),
                        base_host: String::new(),
                        share_id: String::new(),
                        router_version: String::new(),
                        reconcile_status: crate::models::ReconcileStatus::parse(&reconcile),
                        reconcile_detail: String::new(),
                        input_tokens: None,
                        output_tokens: None,
                        started_at: None,
                        finished_at: None,
                        duration_ms: duration,
                        created_at: 0,
                    },
                    an,
                    pn,
                    drawer_url,
                ));
            }
            let tz = store::load_settings(conn)?.display_utc_offset_minutes;
            Ok(Some(Data {
                run,
                env_name,
                cells,
                tz,
            }))
        })
        .await?;
    let Some(data) = data else {
        return Err(WebError::not_found(format!("运行 #{} 不存在", id)));
    };

    let (run_status_class, run_status_label) = run_status_class(data.run.status);
    let duration = match (data.run.started_at, data.run.finished_at) {
        (Some(s), Some(f)) => duration_text(Some(f - s)),
        _ => String::new(),
    };

    let cells = data
        .cells
        .into_iter()
        .map(|(cell, agent_name, provider_name, drawer_url)| RunCellRow {
            drawer_url,
            agent_name,
            provider_name,
            status_class: status_class(cell.status),
            status_label: cell.status.label(),
            summary: cell.summary.clone(),
            agent_version: cell.agent_version.clone(),
            reconcile_label: cell
                .reconcile_status
                .map(|r| r.label().to_string())
                .unwrap_or_else(|| "—".to_string()),
            duration_text: duration_text(cell.duration_ms),
        })
        .collect();

    let page = RunDetailPage {
        nav: "runs",
        asset_version: ASSET_VERSION,
        toast: String::new(),
        run_id: data.run.id,
        env_name: data.env_name,
        scope: data.run.scope.clone(),
        scenarios: scenario_short_list(&data.run.scenarios),
        trigger_label: data.run.trigger.label(),
        status_class: run_status_class,
        status_label: run_status_label,
        progress: format!("{}/{}", data.run.completed, data.run.total),
        router_version: data.run.router_version.clone(),
        created_text: util::format_time(data.run.created_at, data.tz),
        duration_text: duration,
        note: data.run.note.clone(),
        cells,
    };
    Ok(render(&page)?.into_response())
}

// ---------------------------------------------------------------------------
// Audits
// ---------------------------------------------------------------------------

pub(crate) async fn audits() -> Response {
    Redirect::to("/admin/runs#audit").into_response()
}

async fn resolve_cell_ids(
    state: &WebState,
    env_slug: String,
    agent_key: String,
    provider_key: String,
) -> Result<(i64, i64, i64), WebError> {
    state
        .app
        .db(move |conn| {
            let env = store::get_environment_by_slug(conn, &env_slug)?
                .ok_or_else(|| anyhow::anyhow!("no such environment"))?;
            let agent = store::list_agents(conn)?
                .into_iter()
                .find(|a| a.key == agent_key)
                .ok_or_else(|| anyhow::anyhow!("no such agent"))?;
            let provider = store::list_providers(conn)?
                .into_iter()
                .find(|p| p.key == provider_key)
                .ok_or_else(|| anyhow::anyhow!("no such provider"))?;
            Ok((env.id, agent.id, provider.id))
        })
        .await
        .map_err(|e| WebError::not_found(e.to_string()))
}

fn refresh_response(text: &'static str) -> Response {
    let mut response = (axum::http::StatusCode::OK, text).into_response();
    response.headers_mut().insert(
        "HX-Trigger",
        axum::http::HeaderValue::from_static("matrix-refresh"),
    );
    response
}

/// POST trigger: cancel a queued or running cell.
pub(crate) async fn cell_stop(
    State(state): State<WebState>,
    ip: ClientIp,
    Path((env_slug, agent_key, provider_key)): Path<(String, String, String)>,
) -> Result<Response, WebError> {
    let ids = resolve_cell_ids(&state, env_slug, agent_key, provider_key).await?;
    let outcome = state
        .app
        .orchestrator
        .cancel_cell(ids.0, ids.1, ids.2)
        .map_err(|e| WebError::internal(anyhow::anyhow!(e)))?;
    audit(
        &state,
        ip,
        "cell_stop",
        &format!("cell {}:{}:{} stop requested", ids.0, ids.1, ids.2),
    )
    .await;
    Ok(refresh_response(match outcome {
        crate::runner::orchestrator::CellCancelOutcome::QueuedRemoved(_) => "已移出队列",
        crate::runner::orchestrator::CellCancelOutcome::RunningSignalled => "停止信号已发送",
        crate::runner::orchestrator::CellCancelOutcome::NotFound => "格子未在运行",
    }))
}

/// Toggle whether this individual cell is enrolled in automatic scheduling.
/// Only native pairs participate at all: they default to enrolled, so the
/// toggle flips the effective state (explicit opt-out or re-enrollment).
/// Non-native cells can never be auto-scheduled and are rejected here.
pub(crate) async fn cell_auto_toggle(
    State(state): State<WebState>,
    ip: ClientIp,
    Path((env_slug, agent_key, provider_key)): Path<(String, String, String)>,
) -> Result<Response, WebError> {
    let resolved = state
        .app
        .db(move |conn| {
            let env = store::get_environment_by_slug(conn, &env_slug)?
                .ok_or_else(|| anyhow::anyhow!("no such environment"))?;
            let agent = store::list_agents(conn)?
                .into_iter()
                .find(|a| a.key == agent_key)
                .ok_or_else(|| anyhow::anyhow!("no such agent"))?;
            let provider = store::list_providers(conn)?
                .into_iter()
                .find(|p| p.key == provider_key)
                .ok_or_else(|| anyhow::anyhow!("no such provider"))?;
            let native = crate::matrix::is_native_pair(&agent, &provider);
            let explicit = store::cell_auto_states(conn, env.id)?
                .get(&(agent.id, provider.id))
                .copied();
            Ok((env.id, agent.id, provider.id, native, explicit))
        })
        .await
        .map_err(|e: anyhow::Error| WebError::not_found(e.to_string()))?;
    let (env_id, agent_id, provider_id, native, explicit) = resolved;
    if !native {
        return Ok((
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "自动调度仅覆盖供应商原生 CLI 格子；此组合只能手工启动",
        )
            .into_response());
    }
    let now = util::now_millis();
    // The effective state defaults to enrolled for native pairs; the stored
    // row is purely the override, so the toggle must invert the effective
    // state, not the raw row.
    let current = explicit.unwrap_or(true);
    let enabled = !current;
    state
        .app
        .db(move |conn| {
            store::set_cell_auto_enabled(conn, env_id, agent_id, provider_id, enabled, now)?;
            Ok(())
        })
        .await?;
    audit(
        &state,
        ip,
        "cell_auto_toggled",
        &format!(
            "cell {}:{}:{} auto={}",
            env_id, agent_id, provider_id, enabled
        ),
    )
    .await;
    Ok(refresh_response(if enabled {
        "自动已启用"
    } else {
        "自动已停用"
    }))
}

/// Global automatic execution switch. Manual cell starts remain available in
/// both states; this controls only scheduler-originated work.
pub(crate) async fn matrix_auto_toggle(
    State(state): State<WebState>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let enabled = state
        .app
        .db(|conn| {
            let settings = store::load_settings(conn)?;
            let enable = settings.paused;
            store::set_setting(conn, "paused", if enable { "false" } else { "true" })?;
            Ok(enable)
        })
        .await?;
    audit(
        &state,
        ip,
        "matrix_auto_toggled",
        &format!("automatic scheduling enabled={enabled}"),
    )
    .await;
    Ok(refresh_response(if enabled {
        "自动调度已启用"
    } else {
        "自动调度已停用"
    }))
}

/// Form of the automation card's scheduler knobs. Everything has a sane
/// range-validated default; the schedule is a checkbox + time pair stored as
/// the established `daily@HH:MM` / `off` spec.
#[derive(Debug, Deserialize)]
pub(crate) struct AutoConfigForm {
    #[serde(default)]
    resource_sync_enabled: String,
    #[serde(default)]
    schedule_enabled: String,
    #[serde(default)]
    schedule_time: String,
    #[serde(default)]
    version_check_mins: String,
    #[serde(default)]
    auto_on_version: String,
    #[serde(default)]
    retry_on_error: String,
    #[serde(default)]
    retry_backoff_secs: String,
    #[serde(default)]
    daily_budget: String,
    #[serde(default)]
    stale_after_days: String,
}

fn parse_bounded(raw: &str, lo: i64, hi: i64, fallback: i64) -> i64 {
    raw.trim().parse::<i64>().unwrap_or(fallback).clamp(lo, hi)
}

pub(crate) async fn matrix_auto_config(
    State(state): State<WebState>,
    ip: ClientIp,
    Form(form): Form<AutoConfigForm>,
) -> Result<Response, WebError> {
    for (field, raw, min, max) in [
        ("资源同步间隔", &form.version_check_mins, 5, 1440),
        ("重试次数", &form.retry_on_error, 0, 5),
        ("重试间隔", &form.retry_backoff_secs, 10, 86400),
        ("预算", &form.daily_budget, 1, 100000),
        ("过期天数", &form.stale_after_days, 1, 365),
    ] {
        if !raw
            .trim()
            .parse::<i64>()
            .is_ok_and(|n| (min..=max).contains(&n))
        {
            return Err(WebError::bad_request(format!(
                "{field} 需要在 {min} 到 {max} 之间"
            )));
        }
    }
    let schedule = if !form.schedule_enabled.is_empty() {
        let time = form.schedule_time.trim();
        // Reject malformed clock faces rather than silently dropping the
        // operator's intent; HH:MM with HH<24, MM<60.
        let valid = time.is_ascii()
            && time.len() == 5
            && time.as_bytes()[2] == b':'
            && time[..2].parse::<u32>().map(|h| h < 24).unwrap_or(false)
            && time[3..].parse::<u32>().map(|m| m < 60).unwrap_or(false);
        if valid {
            format!("daily@{time}")
        } else {
            return Ok(refresh_response("时间格式无效，应为 HH:MM"));
        }
    } else {
        "off".to_string()
    };
    let entries: Vec<(&str, String)> = vec![
        (
            "resource_sync_enabled",
            if !form.resource_sync_enabled.is_empty() {
                "true"
            } else {
                "false"
            }
            .to_string(),
        ),
        ("schedule", schedule.clone()),
        (
            "version_check_interval_mins",
            parse_bounded(&form.version_check_mins, 5, 1440, 60).to_string(),
        ),
        (
            "auto_run_on_version_change",
            if !form.auto_on_version.is_empty() {
                "true"
            } else {
                "false"
            }
            .to_string(),
        ),
        (
            "retry_on_error",
            parse_bounded(&form.retry_on_error, 0, 5, 1).to_string(),
        ),
        (
            "retry_backoff_secs",
            parse_bounded(&form.retry_backoff_secs, 10, 86400, 30).to_string(),
        ),
        (
            "daily_invocation_budget",
            parse_bounded(&form.daily_budget, 1, 100000, 400).to_string(),
        ),
        (
            "stale_after_days",
            parse_bounded(&form.stale_after_days, 1, 365, 60).to_string(),
        ),
    ];
    state
        .app
        .db(move |conn| {
            let tx = conn.unchecked_transaction()?;
            for (key, value) in &entries {
                store::set_setting(&tx, key, value)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
    audit(
        &state,
        ip,
        "matrix_auto_configured",
        &format!("scheduler config saved, schedule={schedule}"),
    )
    .await;
    Ok(axum::response::Redirect::to("/admin/matrix?saved=1").into_response())
}

/// POST trigger: enqueue a full three-scenario run for one cell (M2 wiring).
pub(crate) async fn cell_run(
    State(state): State<WebState>,
    Query(query): Query<ConnectionQuery>,
    Path((env_slug, agent_key, provider_key)): Path<(String, String, String)>,
) -> Result<Response, WebError> {
    let ids = state
        .app
        .db(move |conn| {
            let env = store::get_environment_by_slug(conn, &env_slug)?
                .ok_or_else(|| anyhow::anyhow!("no such environment"))?;
            let agent = store::list_agents(conn)?
                .into_iter()
                .find(|a| a.key == agent_key)
                .ok_or_else(|| anyhow::anyhow!("no such agent"))?;
            let provider = store::list_providers(conn)?
                .into_iter()
                .find(|p| p.key == provider_key)
                .ok_or_else(|| anyhow::anyhow!("no such provider"))?;
            let context = store::execution_context(conn, env.id, agent.id, provider.id)?;
            let digest = run_context(&context, &agent, query.recommended);
            if context.is_empty() || query.run.is_some() || query.context.as_ref() != Some(&digest)
            {
                anyhow::bail!("stale_context");
            }
            if query.recommended {
                anyhow::ensure!(
                    provider.provider_type == "opencode_zen"
                        && matches!(agent.router_agent_key.as_str(), "claude-code" | "codex"),
                    "此组合没有推荐连接"
                );
            }
            let target = store::get_target_by_pair(conn, provider.id, env.id)?;
            anyhow::ensure!(
                env.allow_inference
                    && agent.enabled
                    && provider.enabled
                    && crate::matrix::cell_availability(&env, &agent, target.as_ref())
                        .is_runnable(),
                "当前组合未允许推理、未配置或不支持此协议"
            );
            Ok((env.id, agent.id, provider.id, context))
        })
        .await
        .map_err(|e| {
            if e.to_string() == "stale_context" {
                WebError::Conflict("执行配置已变化，请刷新后确认目标、机器和模型。".into())
            } else {
                WebError::not_found(e.to_string())
            }
        })?;
    let mut job = crate::runner::orchestrator::CellRunRequest::new(
        ids.0,
        ids.1,
        ids.2,
        crate::models::Scenario::ALL.to_vec(),
    );
    if state
        .app
        .service_action
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err(WebError::bad_request("维护中"));
    }
    job = job.with_context(ids.3);
    job.recommended = query.recommended;
    state
        .app
        .orchestrator
        .enqueue_job(job)
        .map_err(|e| WebError::bad_request(e.to_string()))?;
    let mut response = (
        axum::http::StatusCode::OK,
        [("HX-Trigger", "run-queued")],
        "已加入队列",
    )
        .into_response();
    response.headers_mut().insert(
        "HX-Trigger",
        axum::http::HeaderValue::from_static("matrix-refresh"),
    );
    Ok(response)
}
