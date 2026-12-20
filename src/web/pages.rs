//! Read-mostly admin pages: dashboard, matrix, cell drawer, runs and audits
//! (PLAN §9.2/§9.3/§9.5 + the audit half of §9.6).

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

use super::{
    audit, duration_text, rel_time, render, status_class, status_icon, step_dot_class,
    step_status_class, ClientIp, FlashQuery, WebError, WebState, ASSET_VERSION,
};
use crate::models::{
    Agent, CellResult, CellStatus, Environment, Protocol, Provider, RunStatus, Scenario, StepStatus,
    Target, Trigger,
};
use crate::store;
use crate::util;

// ---------------------------------------------------------------------------
// Dashboard
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/dashboard.html")]
struct DashboardPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    uptime_text: String,
    paused: bool,
    active_runs: i64,
    enabled_agents: i64,
    total_agents: i64,
    enabled_providers: i64,
    total_providers: i64,
    target_count: i64,
    last_run_text: String,
    envs: Vec<EnvCard>,
}

struct EnvCard {
    id: i64,
    slug: String,
    name: String,
    public: bool,
    allow_inference: bool,
    revision: i64,
    router_host: String,
    pass_count: i64,
    partial_count: i64,
    fail_count: i64,
    error_count: i64,
}

pub(crate) async fn dashboard(
    State(state): State<WebState>,
    Query(flash): Query<FlashQuery>,
) -> Result<Response, WebError> {
    struct Snapshot {
        envs: Vec<(Environment, i64, i64, i64, i64)>,
        total_agents: i64,
        enabled_agents: i64,
        total_providers: i64,
        enabled_providers: i64,
        target_count: i64,
        paused: bool,
    }
    let snap = state
        .app
        .db(|conn| {
            let envs = store::list_environments(conn)?;
            let mut env_rows = Vec::new();
            for env in envs {
                let (mut pass, mut partial, mut fail, mut error) = (0i64, 0i64, 0i64, 0i64);
                for cell in store::latest_cell_results(conn, env.id)? {
                    match cell.status {
                        CellStatus::Pass => pass += 1,
                        CellStatus::Partial => partial += 1,
                        CellStatus::Fail => fail += 1,
                        CellStatus::Error => error += 1,
                        _ => {}
                    }
                }
                env_rows.push((env, pass, partial, fail, error));
            }
            let agents = store::list_agents(conn)?;
            let providers = store::list_providers(conn)?;
            let settings = store::load_settings(conn)?;
            Ok(Snapshot {
                envs: env_rows,
                total_agents: agents.len() as i64,
                enabled_agents: agents.iter().filter(|a| a.enabled).count() as i64,
                total_providers: providers.len() as i64,
                enabled_providers: providers.iter().filter(|p| p.enabled).count() as i64,
                target_count: store::list_targets(conn)?.len() as i64,
                paused: settings.paused,
            })
        })
        .await?;

    let now = util::now_millis();
    let active_runs = *state.app.active_runs.read().await;
    let last_run = *state.app.last_run_finished_at.read().await;
    let last_run_text = match last_run {
        Some(ts) => rel_time(ts, now),
        None => "—".to_string(),
    };
    let uptime_text = uptime_text(now - state.app.started_at);

    let envs = snap
        .envs
        .into_iter()
        .map(|(env, pass_count, partial_count, fail_count, error_count)| EnvCard {
            id: env.id,
            slug: env.slug.clone(),
            name: env.name.clone(),
            public: env.public,
            allow_inference: env.allow_inference,
            revision: env.revision,
            router_host: host_of(&env.router_url),
            pass_count,
            partial_count,
            fail_count,
            error_count,
        })
        .collect();

    let page = DashboardPage {
        nav: "dashboard",
        asset_version: ASSET_VERSION,
        toast: flash.toast("已保存"),
        uptime_text,
        paused: snap.paused,
        active_runs,
        enabled_agents: snap.enabled_agents,
        total_agents: snap.total_agents,
        enabled_providers: snap.enabled_providers,
        total_providers: snap.total_providers,
        target_count: snap.target_count,
        last_run_text,
        envs,
    };
    Ok(render(&page)?.into_response())
}

/// "3 小时 12 分钟" style uptime text.
fn uptime_text(ms: i64) -> String {
    if ms < 60_000 {
        return "不到 1 分钟".to_string();
    }
    let mins = ms / 60_000;
    if mins < 60 {
        return format!("{} 分钟", mins);
    }
    let hours = mins / 60;
    if hours < 48 {
        return format!("{} 小时 {} 分钟", hours, mins % 60);
    }
    format!("{} 天", hours / 24)
}

/// Host portion of a URL for display, never falling back to the raw value's
/// credentials or path.
fn host_of(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let after_scheme = trimmed.split("://").nth(1).unwrap_or(trimmed);
    after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .to_string()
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
    env_slug: String,
    env_options: Vec<EnvOption>,
    filter: String,
    count_all: i64,
    count_problem: i64,
    count_notrun: i64,
    count_stale: i64,
    automation_enabled: bool,
    cols: Vec<MatrixCol>,
    rows: Vec<MatrixRow>,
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
    regressed: bool,
    dots: Vec<ScenarioDot>,
    rel_time: String,
    aria: String,
    active: bool,
    can_run: bool,
    auto_enabled: bool,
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
    env: Environment,
    envs: Vec<Environment>,
    agents: Vec<Agent>,
    providers: Vec<Provider>,
    targets: Vec<Target>,
    cells: Vec<CellResult>,
    /// scenario status per (cell_result_id, scenario index)
    dots: std::collections::HashMap<i64, [Option<StepStatus>; 3]>,
    stale_after_days: i64,
    automation_enabled: bool,
    auto_cells: std::collections::HashSet<(i64, i64)>,
}

fn load_matrix_data(conn: &Connection, env_slug: Option<&str>) -> anyhow::Result<Option<MatrixData>> {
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
    let cells = store::latest_cell_results(conn, env.id)?;

    // Scenario dots for every visible cell in one query.
    let mut dots: std::collections::HashMap<i64, [Option<StepStatus>; 3]> = std::collections::HashMap::new();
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
                dots.entry(cell_id).or_insert([None, None, None])[idx] = Some(StepStatus::parse(&status));
            }
        }
    }

    let env_id = env.id;
    Ok(Some(MatrixData {
        targets: store::list_targets_for_environment(conn, env.id)?,
        agents: store::list_agents(conn)?
            .into_iter()
            .filter(|a| a.enabled)
            .collect(),
        providers: store::list_providers(conn)?
            .into_iter()
            .filter(|p| p.enabled)
            .collect(),
        cells,
        env,
        envs,
        dots,
        automation_enabled: !settings.paused,
        auto_cells: store::cell_auto_map(conn, env_id)?,
        stale_after_days: settings.stale_after_days,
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
    let Some(target) = target else {
        return CellVisual::Unconfigured;
    };
    if target.effective_base_url(env).is_empty() || target.effective_api_key(env).is_empty() {
        return CellVisual::Unconfigured;
    }
    if !target.serves(agent.protocol) || target.model_for(agent.protocol).trim().is_empty() {
        return CellVisual::NotApplicable;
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
) -> Result<Response, WebError> {
    let slug = query.env.clone();
    let data = state
        .app
        .db(move |conn| load_matrix_data(conn, slug.as_deref()))
        .await?;
    let Some(data) = data else {
        // No environments at all: render the empty-state page.
        let page = MatrixPage {
            nav: "matrix",
            asset_version: ASSET_VERSION,
            toast: if query.saved.is_some() { "已保存".to_string() } else { String::new() },
            env_slug: String::new(),
            env_options: vec![],
            filter: "all".to_string(),
            count_all: 0,
            count_problem: 0,
            count_notrun: 0,
            count_stale: 0,
            automation_enabled: false,
            cols: vec![],
            rows: vec![],
        };
        return Ok(render(&page)?.into_response());
    };

    let now = util::now_millis();
    let stale_after_ms = data.stale_after_days.max(1) * 86_400_000;
    let filter = query.filter.clone().unwrap_or_else(|| "all".to_string());

    let cols: Vec<MatrixCol> = data
        .providers
        .iter()
        .map(|p| {
            let target = data.targets.iter().find(|t| t.provider_id == p.id);
            let target_ok = target
                .map(|t| {
                    !t.effective_base_url(&data.env).is_empty() && !t.effective_api_key(&data.env).is_empty()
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

    let mut rows = Vec::new();
    for agent in &data.agents {
        let mut cells = Vec::new();
        for provider in &data.providers {
            let target = data.targets.iter().find(|t| t.provider_id == provider.id);
            let latest = data
                .cells
                .iter()
                .find(|c| c.agent_id == agent.id && c.provider_id == provider.id);
            let visual = cell_visual(agent, target, &data.env, latest);

            let stale = match (visual, latest) {
                (CellVisual::Status(_), Some(cell)) => {
                    let time_stale = now - cell.created_at > stale_after_ms;
                    let version_stale = !agent.last_version.is_empty()
                        && !cell.agent_version.is_empty()
                        && agent.last_version != cell.agent_version;
                    time_stale || version_stale
                }
                _ => false,
            };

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

            let dim = match filter.as_str() {
                "problem" => !problem,
                "notrun" => visual != CellVisual::NotRun,
                "stale" => !stale,
                _ => false,
            };

            let (mut text_class, mut icon, mut state_label) = match visual {
                CellVisual::Unconfigured => ("tx-muted", "—", "未配置".to_string()),
                CellVisual::NotApplicable => (
                    "tx-muted",
                    "▨",
                    format!("无 {}", agent.protocol.short()),
                ),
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

            let dots = match latest {
                Some(cell) => {
                    let states = data.dots.get(&cell.id).copied().unwrap_or([None, None, None]);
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
            let aria = format!(
                "{} × {}：{}{}",
                agent.name,
                provider.name,
                state_label,
                if rel.is_empty() {
                    String::new()
                } else {
                    format!("，{}", rel)
                }
            );

            let base_url = format!(
                "/admin/cells/{}/{}/{}",
                data.env.slug, agent.key, provider.key
            );
            let running = state.app.orchestrator.cell_is_running(
                data.env.id,
                agent.id,
                provider.id,
            );
            let queued = state.app.orchestrator.cell_is_queued(
                data.env.id,
                agent.id,
                provider.id,
            );
            let active = running
                || queued
                || latest
                    .map(|cell| cell.status.is_active())
                    .unwrap_or(false);
            if running || queued {
                text_class = "tx-running";
                icon = if running { "●" } else { "·" };
                state_label = if running {
                    "运行中".to_string()
                } else {
                    "排队中".to_string()
                };
            }
            cells.push(MatrixCell {
                drawer_url,
                dim,
                text_class: text_class.to_string(),
                icon,
                state_label,
                stale,
                regressed: false, // regression overlay lands with the run engine (M2)
                dots,
                rel_time: rel,
                aria,
                active,
                can_run: matches!(visual, CellVisual::NotRun | CellVisual::Status(_)),
                auto_enabled: data.auto_cells.contains(&(agent.id, provider.id)),
                run_url: format!("{base_url}/run"),
                stop_url: format!("{base_url}/stop"),
                auto_url: format!("{base_url}/auto"),
            });
        }
        rows.push(MatrixRow {
            name: agent.name.clone(),
            protocol_short: agent.protocol.short(),
            version: agent.last_version.clone(),
            cells,
        });
    }

    let page = MatrixPage {
        nav: "matrix",
        asset_version: ASSET_VERSION,
        toast: if query.saved.is_some() { "已保存".to_string() } else { String::new() },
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
        cols,
        rows,
    };
    Ok(render(&page)?.into_response())
}

// ---------------------------------------------------------------------------
// Cell drawer (htmx fragment)
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/cell_drawer.html")]
struct CellDrawer {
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
    history: Vec<&'static str>,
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
        agent: Agent,
        provider: Provider,
        env: Environment,
        target: Option<Target>,
        latest: Option<CellResult>,
        version: i64,
        other_status: String,
        review_job: Option<crate::reconcile::ReconcileJob>,
        scenarios: Vec<(String, String, String, Option<i64>, DrawerEvidence)>,
        history: Vec<CellStatus>,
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
                "SELECT status FROM cell_results \
                 WHERE environment_id = ?1 AND agent_id = ?2 AND provider_id = ?3 AND cli_mode=?4 \
                 ORDER BY id DESC LIMIT 20",
            )?;
            let rows = stmt.query_map(rusqlite::params![env.id, agent.id, provider.id, mode], |row| row.get::<_, String>(0))?;
            let mut history = Vec::new();
            for row in rows {
                history.push(CellStatus::parse(&row?));
            }

            Ok::<_, anyhow::Error>(Data {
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
    let visual = cell_visual(&data.agent, data.target.as_ref(), &data.env, data.latest.as_ref());
    let (state_class, state_label) = match visual {
        CellVisual::Unconfigured => ("st-none".to_string(), "未配置".to_string()),
        CellVisual::NotApplicable => ("st-na".to_string(), "不适用".to_string()),
        CellVisual::NotRun => ("st-none".to_string(), "未运行".to_string()),
        CellVisual::Status(status) => (status_class(status).to_string(), status.label().to_string()),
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

    let history = data
        .history
        .iter()
        .map(|s| match s {
            CellStatus::Pass => "dot-pass",
            CellStatus::Partial => "dot-partial",
            CellStatus::Fail => "dot-fail",
            _ => "dot-error",
        })
        .collect();

    let agent_text = {
        let mut text = data.agent.name.clone();
        if let Some(cell) = &data.latest {
            if !cell.agent_version.is_empty() {
                text = format!("{} {}（sha256 {}…）", data.agent.name, cell.agent_version, &cell.binary_sha256.chars().take(4).collect::<String>());
            }
        } else if !data.agent.last_version.is_empty() {
            text = format!("{} {}", data.agent.name, data.agent.last_version);
        }
        format!("{} · {}", text, data.agent.protocol.short())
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

    let tpl = CellDrawer {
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

fn load_runs(conn: &Connection, limit: i64) -> anyhow::Result<Vec<RunRowRaw>> {
    let mut stmt = conn.prepare(
        "SELECT r.id, r.environment_id, r.scope, r.scenarios, r.trigger, r.status, r.total,
                r.completed, r.router_version, r.note, r.created_at, r.started_at, r.finished_at,
                e.name
         FROM runs r JOIN environments e ON e.id = r.environment_id
         ORDER BY r.id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit], |row| {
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

fn load_audit_entries(conn: &Connection, tz: i64, limit: i64) -> anyhow::Result<Vec<AuditRow>> {
    let mut stmt = conn.prepare(
        "SELECT at, actor_ip, action, detail FROM audit_log ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit], |row| {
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
    let (rows, audit_entries, tz) = state
        .app
        .db(|conn| {
            let tz = store::load_settings(conn)?.display_utc_offset_minutes;
            Ok((load_runs(conn, 200)?, load_audit_entries(conn, tz, 200)?, tz))
        })
        .await?;

    let now = util::now_millis();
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
                        c.duration_ms, a.name, p.name, e.slug, a.key, p.key, c.cli_mode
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
                    row.get::<_, String>(7)?,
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
    response
        .headers_mut()
        .insert("HX-Trigger", axum::http::HeaderValue::from_static("matrix-refresh"));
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
pub(crate) async fn cell_auto_toggle(
    State(state): State<WebState>,
    ip: ClientIp,
    Path((env_slug, agent_key, provider_key)): Path<(String, String, String)>,
) -> Result<Response, WebError> {
    let ids = resolve_cell_ids(&state, env_slug, agent_key, provider_key).await?;
    let now = util::now_millis();
    let enabled = state
        .app
        .db(move |conn| {
            let current = store::cell_auto_enabled(conn, ids.0, ids.1, ids.2)?;
            store::set_cell_auto_enabled(conn, ids.0, ids.1, ids.2, !current, now)?;
            Ok(!current)
        })
        .await?;
    audit(
        &state,
        ip,
        "cell_auto_toggled",
        &format!("cell {}:{}:{} auto={}", ids.0, ids.1, ids.2, enabled),
    )
    .await;
    Ok(refresh_response(if enabled { "自动已启用" } else { "自动已停用" }))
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
    Ok(refresh_response(if enabled { "自动调度已启用" } else { "自动调度已停用" }))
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
            if query.recommended {
                anyhow::ensure!(
                    provider.provider_type == "opencode_zen"
                        && matches!(agent.router_agent_key.as_str(), "claude-code" | "codex"),
                    "此组合没有推荐连接"
                );
            }
            Ok((env.id, agent.id, provider.id))
        })
        .await
        .map_err(|e| WebError::not_found(e.to_string()))?;
    let mut job = crate::runner::orchestrator::CellRunRequest::new(
        ids.0,
        ids.1,
        ids.2,
        crate::models::Scenario::ALL.to_vec(),
    );
    job.recommended = query.recommended;
    state
        .app
        .orchestrator
        .enqueue_job(job)
        .map_err(|e| WebError::internal(anyhow::anyhow!(e)))?;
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
