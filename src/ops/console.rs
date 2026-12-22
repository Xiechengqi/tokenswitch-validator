//! Web-session adapter for the fixed ops handlers. No HTTP proxy or client-selected host.
use super::*;
use crate::web::{self, SessionToken, WebState};
use axum::extract::Query;
use std::sync::atomic::Ordering;

const SPEC: &str = include_str!(concat!(env!("OUT_DIR"), "/console.json"));
const YAML: &str = include_str!(concat!(env!("OUT_DIR"), "/console.yaml"));

pub(super) fn operation_id(operation: &str) -> Option<String> {
    static IDS: std::sync::OnceLock<std::collections::HashMap<String, String>> =
        std::sync::OnceLock::new();
    IDS.get_or_init(|| {
        let spec: Value = serde_json::from_str(SPEC).unwrap();
        let mut ids = std::collections::HashMap::new();
        for (path, methods) in spec["paths"].as_object().unwrap() {
            for (method, op) in methods.as_object().unwrap() {
                let m = method.to_uppercase();
                for path in [
                    path.to_owned(),
                    path.replacen("/api/ops/", "/admin/api/ops/", 1),
                ] {
                    ids.insert(
                        format!("{m} {path}"),
                        op["operationId"].as_str().unwrap().to_owned(),
                    );
                }
            }
        }
        ids
    })
    .get(operation)
    .cloned()
}

#[derive(askama::Template)]
#[template(path = "web/api_console.html")]
struct Page {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
}

pub(crate) fn routes(app: Arc<AppState>) -> Router<WebState> {
    let restricted = Router::new()
        .nest("/admin/api/ops/v1", operations())
        .route("/admin/api/history", get(history))
        .route_layer(middleware::from_fn_with_state(app.clone(), gate));
    Router::new()
        .merge(restricted)
        .route(
            "/admin/api",
            get(|| async {
                web::render(&Page {
                    nav: "api",
                    asset_version: web::ASSET_VERSION,
                    toast: String::new(),
                })
            }),
        )
        .route(
            "/admin/api/openapi.json",
            get(|| async { ([("content-type", "application/json")], SPEC) }),
        )
        .route(
            "/admin/api/openapi.yaml",
            get(|| async {
                (
                    [
                        ("content-type", "application/yaml"),
                        (
                            "content-disposition",
                            "attachment; filename=validator.openapi.yaml",
                        ),
                    ],
                    YAML,
                )
            }),
        )
        .route("/admin/api/session", get(session))
        .route("/admin/api/authorize", post(authorize))
        .route("/admin/api/deauthorize", post(deauthorize))
        .layer(DefaultBodyLimit::max(16384))
        .with_state(app)
}

#[derive(Clone)]
pub(crate) struct Binding {
    hash: String,
    principal: String,
    expires: i64,
}
impl Binding {
    fn valid(&self, g: &Grant) -> bool {
        self.expires > now() && self.hash == g.sha256 && self.principal == g.principal
    }
}
async fn lookup(hash: String) -> Option<Grant> {
    tokio::task::spawn_blocking(move || grant(&hash))
        .await
        .ok()
        .flatten()
}
async fn info(app: &AppState, key: &str) -> Option<crate::auth::SessionInfo> {
    if !app.config.auth_enabled() || key.is_empty() {
        return None;
    }
    crate::auth::validate_session(app, key, now() / 1000)
        .await
        .filter(|s| !s.must_change_password)
}
pub(super) async fn live(app: &AppState, key: &str, g: &Grant) -> bool {
    app.ops_online.load(Ordering::Acquire)
        && info(app, key)
            .await
            .and_then(|s| s.console)
            .is_some_and(|b| b.valid(g))
}
async fn session(
    State(app): State<Arc<AppState>>,
    Extension(SessionToken(key)): Extension<SessionToken>,
) -> Response {
    let online = app.ops_online.load(Ordering::Acquire);
    let mut out = json!({"online":online,"login":false,"maintenance":app.service_action.load(Ordering::SeqCst)});
    if let Some(session) = info(&app, &key).await {
        out["login"] = json!(true);
        out["csrf"] = json!(session.csrf);
        if let Some(b) = session.console.filter(|b| online && b.expires > now()) {
            if let Some(g) = lookup(b.hash.clone()).await.filter(|g| b.valid(g)) {
                out["grant"] = json!({"principal":g.principal,"scopes":g.scopes,"expires":b.expires.min(g.expires_ms),"rpm":g.per_minute,"targets":g.cells.len()});
            }
        }
    }
    Json(out).into_response()
}
async fn check(
    app: &AppState,
    key: &str,
    h: &HeaderMap,
) -> Result<crate::auth::SessionInfo, &'static str> {
    let s = info(app, key).await.ok_or("login_required")?;
    if h.get("x-console-csrf").and_then(|v| v.to_str().ok()) != Some(&s.csrf)
        || h.get("sec-fetch-site").is_some_and(|v| v != "same-origin")
    {
        return Err("csrf");
    }
    Ok(s)
}
async fn authorize(
    State(app): State<Arc<AppState>>,
    Extension(SessionToken(key)): Extension<SessionToken>,
    h: HeaderMap,
) -> Response {
    if !app.ops_online.load(Ordering::Acquire) {
        return error(403, "ops_disabled");
    }
    let session = match check(&app, &key, &h).await {
        Ok(s) => s,
        Err(e) => return error(403, e),
    };
    let Some(raw) = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| s.len() >= 32)
    else {
        return error(401, "invalid_token");
    };
    let Some(g) = lookup(digest(raw)).await else {
        return error(401, "invalid_token");
    };
    let mut sessions = app.sessions.write().await;
    let Some(s) = sessions.get_mut(&key).filter(|s| s.csrf == session.csrf) else {
        return error(401, "login_required");
    };
    // Invalidate forms left open under an earlier principal in another tab.
    s.csrf = crate::auth::new_session();
    s.console = Some(Binding {
        hash: g.sha256,
        principal: g.principal,
        expires: g.expires_ms.min(now() + 1800000),
    });
    StatusCode::NO_CONTENT.into_response()
}
async fn deauthorize(
    State(app): State<Arc<AppState>>,
    Extension(SessionToken(key)): Extension<SessionToken>,
    h: HeaderMap,
) -> Response {
    let session = match check(&app, &key, &h).await {
        Ok(s) => s,
        Err(e) => return error(403, e),
    };
    if let Some(s) = app
        .sessions
        .write()
        .await
        .get_mut(&key)
        .filter(|s| s.csrf == session.csrf)
    {
        s.csrf = crate::auth::new_session();
        s.console = None;
    }
    StatusCode::NO_CONTENT.into_response()
}
async fn gate(State(app): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if !app.ops_online.load(Ordering::Acquire) {
        return error(403, "ops_disabled");
    }
    let Some(SessionToken(key)) = req.extensions().get::<SessionToken>() else {
        return error(401, "login_required");
    };
    let s = match check(&app, key, req.headers()).await {
        Ok(s) => s,
        Err(e) => return error(403, e),
    };
    let Some(b) = s.console.filter(|b| b.expires > now()) else {
        return error(401, "grant_required");
    };
    let g = lookup(b.hash.clone()).await.filter(|g| b.valid(g));
    dispatch(app, req, next, g, "web_console").await
}

#[derive(Deserialize)]
struct Filter {
    before: Option<i64>,
    operation: Option<String>,
    status: Option<u16>,
    since: Option<i64>,
}
async fn history(
    State(app): State<Arc<AppState>>,
    Extension(g): Extension<Grant>,
    Query(q): Query<Filter>,
) -> Response {
    if !g.has("read") {
        return error(403, "scope");
    }
    app.db(move |c| history_rows(c, g, q))
        .await
        .unwrap_or_else(internal)
}

fn history_rows(c: &Connection, g: Grant, q: Filter) -> Result<Response> {
    let mut stmt=c.prepare("SELECT rowid,at,source,operation_id,status,duration_ms,response_bytes,job_id,error_code,request_id
          FROM ops_audit WHERE principal=?1 AND rowid<?2 AND at>=?3 AND operation_id IS NOT NULL
          AND (?4 IS NULL OR operation_id=?4) AND (?5 IS NULL OR status=?5)
          ORDER BY rowid DESC LIMIT 50")?;
    let mut rows = stmt.query(params![
        g.principal,
        q.before.unwrap_or(i64::MAX),
        q.since.unwrap_or(0),
        q.operation,
        q.status
    ])?;
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        let mut job: Option<String> = r.get(7)?;
        if let Some(id) = job.as_ref() {
            if owned(c, &g, id, "read")?.is_none() {
                job = None;
            }
        }
        out.push(json!({"seq":r.get::<_,i64>(0)?,"at":r.get::<_,i64>(1)?,"source":r.get::<_,String>(2)?,
                "operation":r.get::<_,String>(3)?,"status":r.get::<_,Option<u16>>(4)?,
                "duration_ms":r.get::<_,Option<i64>>(5)?,"bytes":r.get::<_,Option<i64>>(6)?,"job":job,
                "error":r.get::<_,Option<String>>(8)?,"request_id":r.get::<_,Option<String>>(9)?}));
    }
    Ok(Json(out).into_response())
}
