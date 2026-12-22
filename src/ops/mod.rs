//! Shared diagnostics handlers behind separate bearer and Web session gates.
pub(crate) mod console;
pub(crate) mod evidence;
pub(crate) mod lease;
mod report;
use crate::{
    models::Scenario,
    runner::orchestrator::{check_share, CellRunRequest},
    store,
    util::now_millis as now,
    AppState,
};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    principal: String,
    sha256: String,
    expires_ms: i64,
    per_minute: u32,
    scopes: Vec<String>,
    cells: Vec<[String; 4]>,
}
impl Grant {
    fn has(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }
    fn allows(&self, r: &Submit) -> bool {
        self.cells.iter().any(|[e, a, p, s]| {
            e == &r.environment && a == &r.agent && p == &r.provider && s == &r.expected_share_id
        })
    }
    fn execute(&self, r: &Submit) -> bool {
        self.allows(r)
            && self.has("execute")
            && (r.purpose != "matrix" || self.has("publish"))
            && (!r.temporary || self.has("temporary"))
    }
}
fn grants() -> Result<Vec<Grant>> {
    let path = std::env::var("TSV_OPS_GRANTS")?;
    let file = std::fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            file.metadata()?.permissions().mode() & 0o077 == 0,
            "private grants required"
        );
    }
    let list: Vec<Grant> = serde_json::from_reader(file)?;
    for g in &list {
        ensure!(
            !g.principal.is_empty()
                && g.sha256.len() == 64
                && hex::decode(&g.sha256).is_ok()
                && list.iter().filter(|other| other.sha256 == g.sha256).count() == 1,
            "invalid grant"
        );
    }
    Ok(list)
}
pub(super) fn digest(b: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(b))
}
fn grant(hash: &str) -> Option<Grant> {
    grants()
        .ok()?
        .into_iter()
        .find(|g| g.sha256 == hash && g.expires_ms > now())
}
pub async fn listen(app: Arc<AppState>) -> Result<()> {
    let Some(raw) = std::env::var_os("TSV_OPS_LISTEN") else {
        return Ok(());
    };
    let addr: std::net::SocketAddr = raw.to_str().context("ops address")?.parse()?;
    ensure!(addr.ip().is_loopback(), "ops requires loopback");
    grants().map_err(|_| anyhow::anyhow!("invalid TSV_OPS_GRANTS"))?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let stop = app.shutdown.clone();
    let router = operations();
    let router = Router::new()
        .nest("/api/ops/v1", router)
        .layer(DefaultBodyLimit::max(16384))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        .with_state(app.clone());
    let app_online = app.clone();
    app_online
        .ops_online
        .store(true, std::sync::atomic::Ordering::Release);
    tokio::spawn(async move {
        if axum::serve(listener, router)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await
            .is_err()
        {
            app_online
                .ops_online
                .store(false, std::sync::atomic::Ordering::Release);
            tracing::error!("ops listener failed");
        }
    });
    Ok(())
}
fn operations() -> Router<Arc<AppState>> {
    Router::new()
        .route("/cells", get(cells))
        .route("/cells/{env}/{agent}/{provider}", get(cell))
        .route("/jobs", post(submit))
        .route("/jobs/{id}", get(report::status))
        .route("/jobs/{id}/events", get(report::events))
        .route("/jobs/{id}/report", get(report::report))
        .route("/jobs/{id}/bundle", get(report::bundle))
        .route("/jobs/{id}/compare/{other}", get(report::compare))
        .route("/jobs/{id}/artifacts/{artifact}", get(report::artifact))
        .route("/jobs/{id}/cancel", post(cancel))
        .route("/jobs/{id}/replay", post(replay))
        .route("/runs/{run}/report", get(report::history))
}
#[derive(Clone)]
struct ApiError(String);
fn error(code: u16, reason: &str) -> Response {
    (
        StatusCode::from_u16(code).unwrap(),
        Extension(ApiError(reason.to_owned())),
        Json(json!({"error":reason})),
    )
        .into_response()
}
fn internal(_: anyhow::Error) -> Response {
    error(500, "storage_error")
}
async fn auth(State(app): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let hash = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| v.len() >= 32)
        .map(digest);
    let grant = tokio::task::spawn_blocking(move || hash.and_then(|h| grant(&h)))
        .await
        .ok()
        .flatten();
    let foreign = req.headers().contains_key("origin");
    dispatch(app, req, next, grant.filter(|_| !foreign), "external").await
}
async fn dispatch(
    app: Arc<AppState>,
    mut req: Request,
    next: Next,
    grant: Option<Grant>,
    source: &'static str,
) -> Response {
    use axum::body::HttpBody;
    let mut result = if let Some(g) = grant {
        let started = std::time::Instant::now();
        let rid = uuid::Uuid::new_v4().to_string();
        let request_id = rid.clone();
        let principal = g.principal.clone();
        let operation = format!(
            "{} {}",
            req.method(),
            req.extensions()
                .get::<axum::extract::MatchedPath>()
                .map(|p| p.as_str())
                .unwrap_or("unknown")
        );
        let operation_id = console::operation_id(&operation);
        let object = req
            .uri()
            .path()
            .split_once("/jobs/")
            .and_then(|(_, path)| path.split('/').next())
            .and_then(|v| uuid::Uuid::parse_str(v).ok())
            .map(|v| v.to_string());
        let job = object.clone();
        let limit = g.per_minute;
        let audit = app
            .db(move |c| {
                let t = now();
                let count: u32 = c.query_row(
                    "SELECT count(*) FROM ops_audit WHERE principal=?1 AND at>?2",
                    params![principal, t - 60000],
                    |r| r.get(0),
                )?;
                if count >= limit {
                    return Ok(None);
                }
                c.execute(
                    "INSERT INTO ops_audit(at,principal,operation,object,source,request_id,operation_id) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![t, principal, operation, object,source,request_id,operation_id],
                )?;
                Ok(Some(c.last_insert_rowid()))
            })
            .await;
        match audit {
            Ok(Some(id)) => {
                req.extensions_mut().insert(g);
                let mut response = next.run(req).await;
                let duration = started.elapsed().as_millis() as i64;
                let size = response.body().size_hint().exact();
                let reason = response.extensions().get::<ApiError>().map(|e| e.0.clone());
                let job = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.rsplit('/').next())
                    .and_then(|s| uuid::Uuid::parse_str(s).ok())
                    .map(|v| v.to_string())
                    .or(job);
                response
                    .headers_mut()
                    .insert("x-request-id", rid.parse().unwrap());
                let code = response.status().as_u16();
                let _ = app
                    .db(move |c| {
                        c.execute(
                            "UPDATE ops_audit SET status=?1,duration_ms=?3,response_bytes=?4,job_id=?5,error_code=?6 WHERE rowid=?2",
                            params![code, id,duration,size,job,reason],
                        )?;
                        Ok(())
                    })
                    .await;
                response
            }
            Ok(None) => error(429, "rate_limit"),
            Err(e) => internal(e),
        }
    } else {
        error(401, "unauthorized")
    };
    if result.status().is_client_error()
        && result
            .headers()
            .get("content-type")
            .is_some_and(|v| v != "application/json")
    {
        result = error(result.status().as_u16(), "invalid_request");
    }
    result
        .headers_mut()
        .insert("cache-control", "private, no-store".parse().unwrap());
    result
        .headers_mut()
        .insert("x-content-type-options", "nosniff".parse().unwrap());
    result
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Submit {
    environment: String,
    agent: String,
    provider: String,
    expected_context: String,
    expected_share_id: String,
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default = "diagnostic")]
    purpose: String,
    #[serde(default = "all")]
    scenarios: Vec<String>,
    #[serde(default)]
    temporary: bool,
}
fn default_mode() -> String {
    "default".into()
}
fn diagnostic() -> String {
    "diagnostic".into()
}
fn all() -> Vec<String> {
    Scenario::ALL.iter().map(|s| s.as_str().into()).collect()
}
struct Cell {
    info: Value,
    ids: (i64, i64, i64),
    context: String,
    blocked: Option<(u16, &'static str)>,
}
fn resolve(c: &Connection, g: &Grant, e: &str, a: &str, p: &str) -> Result<Option<Cell>> {
    let Some(env) = store::get_environment_by_slug(c, e)? else {
        return Ok(None);
    };
    let Some(agent) = store::list_agents(c)?.into_iter().find(|v| v.key == a) else {
        return Ok(None);
    };
    let Some(provider) = store::list_providers(c)?.into_iter().find(|v| v.key == p) else {
        return Ok(None);
    };
    let t = store::get_target_by_pair(c, provider.id, env.id)?;
    let share = t.as_ref().map_or("", |v| v.share_id.as_str());
    if !g
        .cells
        .iter()
        .any(|[x, y, z, s]| x == e && y == a && z == p && (share.is_empty() || s == share))
    {
        return Ok(None);
    }
    let model = t.as_ref().map(|v| v.model_for(agent.protocol));
    let context = store::execution_context(c, env.id, agent.id, provider.id)?;
    let settings = store::load_settings(c)?;
    let credential = evidence::fingerprint(
        c,
        &t.as_ref()
            .map(|v| v.effective_api_key(&env))
            .unwrap_or_default(),
    )?;
    let binding = digest(serde_json::to_vec(&(
        &context,
        env.id,
        agent.id,
        provider.id,
        &agent.last_version,
        &agent.last_binary_sha256,
        share,
        credential,
        model,
        &env.router_url,
        t.as_ref().map(|v| v.effective_base_url(&env)),
        settings.retry_on_error,
        agent.timeout_secs,
        &agent.version_args,
    ))?);
    let mut modes = vec!["default"];
    if provider.provider_type == "opencode_zen" && crate::seed::zen_preset_app(&agent).is_some() {
        modes.push("recommended");
    }
    let blocked = crate::matrix::submission_block(&env, &agent, &provider, t.as_ref())
        .or_else(|| share.is_empty().then_some((422, "missing_share")))
        .or_else(|| {
            check_share(c, env.id, provider.id, now())
                .err()
                .map(|err| enqueue_error(&err))
        });
    let can_delegate = !env.router_url.is_empty()
        && !env.default_api_key.is_empty()
        && t.as_ref()
            .is_some_and(|v| v.effective_api_key(&env) == env.default_api_key)
        && matches!(agent.protocol.as_str(), "messages" | "chat" | "responses");
    use crate::scheduler::Clock;
    let day = crate::scheduler::SystemClock.local_day_start_millis(now());
    let used: i64 = c.query_row(
        "SELECT coalesce(sum(units),0) FROM invocation_debits WHERE at>=?1",
        [day],
        |r| r.get(0),
    )?;
    let cooldown: Option<i64> = c
        .query_row(
            "SELECT until_ms FROM share_cooldowns
         WHERE environment_id=?1 AND share_id=?2 AND until_ms>?3",
            params![env.id, share, now()],
            |r| r.get(0),
        )
        .optional()?;
    let machine = store::machine_for_agent(c, agent.id)?;
    let info = json!({
        "budget_remaining":(settings.daily_invocation_budget-used).max(0),"cooldown_until":cooldown,
        "credential_source":if t.as_ref().is_some_and(|v|!v.api_key.trim().is_empty()){"target"}else{"environment_default"},
        "machine_label":machine.as_ref().map_or_else(||"本机".to_string(),|m|format!("SSH #{}",m.id)),
        "temporary_supported":can_delegate,"environment":e,"agent":a,"provider":p,
        "provider_type":provider.provider_type,"expected_context":binding,"expected_share_id":share,
        "model":model,"protocol":agent.protocol.as_str(),"modes":modes,
        "version":agent.last_version,"binary_sha256":agent.last_binary_sha256,
        "checked_at":agent.version_checked_at,"machine":machine.map(|v|v.id),
        "scenarios":all(),"reserved":crate::scheduler::estimate_cell_invocations(&Scenario::ALL,settings.retry_on_error),
        "blocked":blocked.map(|v|v.1)
    });
    Ok(Some(Cell {
        info,
        ids: (env.id, agent.id, provider.id),
        context,
        blocked,
    }))
}
async fn cell(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Path((e, a, p)): Path<(String, String, String)>,
) -> Response {
    if !g.has("read") {
        return error(403, "scope");
    }
    app.db(move |c| {
        Ok(resolve(c, &g, &e, &a, &p)?
            .map_or_else(|| error(404, "cell"), |v| Json(v.info).into_response()))
    })
    .await
    .unwrap_or_else(internal)
}
async fn cells(State(app): State<Arc<AppState>>, Extension(g): Extension<Grant>) -> Response {
    if !g.has("read") {
        return error(403, "scope");
    }
    app.db(move |c| {
        let mut out = vec![];
        for [e, a, p, _] in &g.cells {
            if let Some(v) = resolve(c, &g, e, a, p)? {
                if !out.contains(&v.info) {
                    out.push(v.info)
                }
            }
        }
        Ok(Json(out).into_response())
    })
    .await
    .unwrap_or_else(internal)
}
fn enqueue_error(e: &anyhow::Error) -> (u16, &'static str) {
    let s = e.to_string();
    if s.contains("限流") {
        (429, "cooldown")
    } else if s.contains("预算") {
        (429, "budget")
    } else if s.contains("维护") || s.contains("已满") {
        (503, "unavailable")
    } else if s.contains("撤回") {
        (403, "share_revoked")
    } else {
        (409, "busy_or_changed")
    }
}
async fn submit(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    headers: HeaderMap,
    Json(r): Json<Submit>,
) -> Response {
    create(app, g, headers, r, None).await
}
async fn replay(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let source = id.clone();
    let owner = g.clone();
    let Ok(Some(r)) = app.db(move |c| owned(c, &owner, &source, "read")).await else {
        return error(404, "job");
    };
    create(app, g, headers, r, Some(id)).await
}
fn accepted(id: &str) -> Response {
    let url = format!("/api/ops/v1/jobs/{id}");
    (
        StatusCode::ACCEPTED,
        [("location", url.clone()), ("retry-after", "2".into())],
        Json(json!({"job_id":id,"location":url})),
    )
        .into_response()
}
static SUBMIT: Mutex<()> = Mutex::new(());
async fn create(
    app: Arc<AppState>,
    g: Grant,
    h: HeaderMap,
    r: Submit,
    source: Option<String>,
) -> Response {
    if !g.execute(&r) {
        return error(403, "scope");
    }
    let Some(key) = h
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.trim().is_empty() && v.len() <= 128)
    else {
        return error(400, "idempotency_key");
    };
    let idem = digest(key);
    tokio::task::spawn_blocking(move || create_sync(&app, &g, r, source, idem))
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("submission worker")))
        .unwrap_or_else(internal)
}

// Serialize the durable idempotency decision with queue admission. Never call
// into the queue while holding the application's connection mutex.
fn create_sync(
    app: &AppState,
    g: &Grant,
    mut r: Submit,
    source: Option<String>,
    idem: String,
) -> Result<Response> {
    let _lock = SUBMIT.lock().map_err(|_| anyhow::anyhow!("submission"))?;
    let list = Scenario::ALL
        .into_iter()
        .filter(|s| r.scenarios.iter().any(|name| name == s.as_str()))
        .collect::<Vec<_>>();
    let valid_list = !list.is_empty() && list.len() == r.scenarios.len();
    if valid_list {
        r.scenarios = list.iter().map(|s| s.as_str().to_owned()).collect();
    }
    let request = serde_json::to_string(&r)?;
    let id = uuid::Uuid::new_v4().to_string();
    let mut job = None;
    let response=app.db.with(|c|{
        let prior=c.query_row(
            "SELECT id,request,source FROM ops_jobs WHERE principal=?1 AND idem=?2",
            params![g.principal,idem],
            |row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?))
        ).optional()?;
        if let Some((old,body,parent))=prior{
            return Ok(if request==body&&source==parent{accepted(&old)}
                      else{error(409,"idempotency_conflict")});
        }
        if app.service_action.load(std::sync::atomic::Ordering::SeqCst){
            return Ok(error(503,"maintenance"))
        }
        let Some(cell) = resolve(c, g, &r.environment, &r.agent, &r.provider)? else {
            return Ok(error(409,"target_changed"))
        };
        if cell.info["expected_context"]!=r.expected_context || cell.info["expected_share_id"]!=r.expected_share_id{
            return Ok(error(409,"stale_context"))
        }
        if let Some((code,msg))=cell.blocked{return Ok(error(code,msg))}
        let supported=cell.info["modes"].as_array().is_some_and(|modes|modes.iter().any(|v|v==&r.mode));
        if !valid_list || !supported || !matches!(r.purpose.as_str(),"matrix"|"diagnostic")
            || (r.temporary && (r.mode!="default"||cell.info["temporary_supported"]!=true))
            || (r.purpose=="matrix" && (r.scenarios!=all()||r.temporary)){
            return Ok(error(422,"unsupported"))
        }
        let reserved=crate::scheduler::estimate_cell_invocations(&list,store::load_settings(c)?.retry_on_error);
        let mut j=CellRunRequest::new(cell.ids.0,cell.ids.1,cell.ids.2,list).with_context(cell.context);
        j.recommended=r.mode=="recommended";
        j.ops_id=Some(id.clone());
        j.diagnostic=r.purpose=="diagnostic";
        c.execute("INSERT INTO ops_jobs(id,principal,token_hash,idem,request,source,state,reserved,created,updated)
            VALUES(?1,?2,?3,?4,?5,?6,'queued',?7,?8,?8)",
            params![id,g.principal,g.sha256,idem,request,source,reserved,now()])?;
        job=Some(j);
        Ok(accepted(&id))
    })?;
    if let Some(j) = job {
        if let Err(e) = app.orchestrator.enqueue_job(j) {
            let (code, msg) = enqueue_error(&e);
            app.db.with(|c| {
                c.execute("DELETE FROM ops_jobs WHERE id=?1 AND state='queued'", [id])?;
                Ok(())
            })?;
            return Ok(error(code, msg));
        }
    }
    Ok(response)
}
fn owned(c: &Connection, g: &Grant, id: &str, scope: &str) -> Result<Option<Submit>> {
    if !g.has(scope) {
        return Ok(None);
    }
    let body: Option<String> = c
        .query_row(
            "SELECT request FROM ops_jobs WHERE id=?1 AND principal=?2",
            params![id, g.principal],
            |r| r.get(0),
        )
        .optional()?;
    Ok(body
        .map(|v| serde_json::from_str::<Submit>(&v))
        .transpose()?
        .filter(|r| g.allows(r)))
}
async fn cancel(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Path(id): Path<String>,
) -> Response {
    let orch = app.orchestrator.clone();
    let job = id.clone();
    let cancelled = app
        .db(move |c| {
            if owned(c, &g, &job, "cancel")?.is_none() {
                return Ok(false);
            }
            c.execute(
                "UPDATE ops_jobs SET state='cancelling',updated=?1,version=version+1
            WHERE id=?2 AND state IN ('queued','starting','running')",
                params![now(), job],
            )?;
            Ok(true)
        })
        .await;
    match cancelled {
        Ok(true) => match orch.remove_ops(&id) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) => internal(e),
        },
        Ok(false) => error(404, "job"),
        Err(e) => internal(e),
    }
}
pub(crate) fn verify_binary(
    c: &Connection,
    id: &str,
    current: &str,
    detected: &str,
    version: &str,
) -> Result<()> {
    let previous: Option<String> = c.query_row(
        "SELECT json_extract(parent.snapshot,'$.agent.binary_sha256') FROM ops_jobs child
         LEFT JOIN ops_jobs parent ON parent.id=child.source WHERE child.id=?1",
        [id],
        |r| r.get(0),
    )?;
    if (!current.is_empty() && current != detected)
        || previous.is_some_and(|v| !v.is_empty() && v != detected)
    {
        let observed = json!({"agent":{"version":version,"binary_sha256":detected}});
        c.execute(
            "UPDATE ops_jobs SET snapshot=?1 WHERE id=?2",
            params![observed.to_string(), id],
        )?;
        anyhow::bail!("binary_changed")
    }
    Ok(())
}
pub(crate) fn verify(c: &Connection, id: &str) -> Result<bool> {
    let (hash, principal, body): (String, String, String) = c.query_row(
        "SELECT token_hash,principal,request FROM ops_jobs
         WHERE id=?1 AND state IN ('queued','starting','running')",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let g = grant(&hash).context("grant expired")?;
    let r: Submit = serde_json::from_str(&body)?;
    ensure!(g.principal == principal && g.execute(&r), "grant revoked");
    let cell = resolve(c, &g, &r.environment, &r.agent, &r.provider)?.context("target changed")?;
    ensure!(
        cell.info["expected_context"] == r.expected_context,
        "target changed"
    );
    if let Some((_, reason)) = cell.blocked {
        anyhow::bail!(reason)
    }
    Ok(r.temporary)
}
pub(crate) fn failure_reason(e: &anyhow::Error) -> &'static str {
    let text = e.to_string();
    if text.contains("grant") {
        "grant_revoked_or_expired"
    } else if text.contains("target") || text.contains("目标") {
        "target_changed"
    } else if text.contains("磁盘") {
        "disk_space"
    } else if text.contains("推理") || text.contains("disabled") {
        "disabled"
    } else if text.contains("撤回") {
        "share_revoked"
    } else if text.contains("限流") {
        "cooldown"
    } else {
        "preflight_or_execution_failed"
    }
}
pub(crate) fn finish(c: &Connection, id: &str, reason: &str) -> Result<()> {
    c.execute("UPDATE ops_jobs SET state=CASE WHEN state='cancelling' OR ?2='cancelled' THEN 'cancelled' ELSE 'rejected' END,reason=?2,updated=?3,version=version+1 WHERE id=?1 AND state IN ('queued','starting','running','cancelling')",params![id,reason,now()])?;
    Ok(())
}
