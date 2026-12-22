//! Admin web layer (PLAN §9, S1.7–S1.14): server-rendered pages with askama,
//! optional cookie-session authentication and embedded static assets.
//! Authentication is opt-in: unless `--admin-password` is given at startup
//! the listener is limited to loopback. Browser writes are origin checked.
//!
//! Everything is mounted by [`router`]; the integration in `main.rs` only
//! needs `mod web;` plus `.merge(web::router(state.clone()))` before
//! `.with_state(state)` in `build_router` (see the crate-level report). The
//! public embed/JSON surface (`/embed`, `/api/v1`, `/m`) is a separate
//! milestone and intentionally not part of this module.

pub mod assets;
pub mod auth_pages;
pub mod crud;
pub mod pages;
pub mod service;
pub mod upgrade;

use std::net::IpAddr;
use std::sync::Arc;

use crate::auth;
use crate::{util, AppState};
use askama::Template;
use axum::{
    extract::{ConnectInfo, FromRequestParts, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};

/// Crate version stamped onto asset URLs so deploys bust caches.
/// Cache-busting query value for  URLs. Asset bytes are immutable
/// per binary build, and the build timestamp is exactly that identity — the
/// package version is not, since it stays constant across releases and left
/// browsers serving stale JS for the max-age hour after an upgrade.
pub const ASSET_VERSION: &str = env!("TSV_BUILD_TIME");

tokio::task_local! {
    /// Whether the request being served runs with authentication enabled.
    /// Scoped by [`admin_auth_mw`] so templates can hide password/logout
    /// controls in open mode without threading a field through every page.
    static AUTH_ENABLED: bool;
}

/// Template helper: `true` unless the current request is served in open
/// (password-less) mode. Defaults to `true` outside the admin middleware.
pub(crate) fn auth_enabled() -> bool {
    AUTH_ENABLED.try_with(|v| *v).unwrap_or(true)
}

/// State for the whole web subtree. The login throttle lives on [`AppState`]
/// itself, so this wrapper exists only to give the subtree its own axum state
/// type without touching `main.rs`.
#[derive(Clone)]
pub struct WebState {
    pub app: Arc<AppState>,
}

/// Session token of the authenticated admin request, inserted into request
/// extensions by [`admin_auth_mw`] so handlers can act on "the current
/// session" (e.g. keep it alive while revoking all others).
#[derive(Clone, Debug)]
pub struct SessionToken(pub String);

/// Build the admin web router: login/logout, admin pages, CRUD forms and
/// embedded static assets. Public endpoints that must stay open are `/login`
/// (+ its `/admin/login` alias), `/logout` (a no-op without a session) and
/// everything under `/assets/`; the plan's `/api/v1`, `/embed` and `/healthz`
/// public surface is outside this module.
pub fn router(state: Arc<AppState>) -> Router {
    let web = WebState { app: state };

    // Authenticated admin area. `route_layer` is scoped to exactly these
    // routes; everything merged in later stays public.
    let admin = Router::new()
        .merge(crate::ops::console::routes(web.app.clone()))
        .route("/admin", get(pages::admin_index))
        .route("/admin/matrix", get(pages::matrix))
        .route(
            "/admin/cells/{env}/{agent}/{provider}",
            get(pages::cell_drawer),
        )
        .route(
            "/admin/cells/{env}/{agent}/{provider}/run",
            post(pages::cell_run),
        )
        .route(
            "/admin/cells/{env}/{agent}/{provider}/stop",
            post(pages::cell_stop),
        )
        .route(
            "/admin/cells/{env}/{agent}/{provider}/auto",
            post(pages::cell_auto_toggle),
        )
        .route("/admin/matrix/auto", post(pages::matrix_auto_toggle))
        .route("/admin/matrix/auto-config", post(pages::matrix_auto_config))
        .route("/admin/runs", get(pages::runs))
        .route("/admin/runs/{id}", get(pages::run_detail))
        .route("/admin/audits", get(pages::audits))
        .route("/admin/events", get(sse_events))
        .route(
            "/admin/password",
            get(auth_pages::password_page).post(auth_pages::password_post),
        )
        .route(
            "/admin/password/modal",
            get(auth_pages::password_modal_get).post(auth_pages::password_modal_post),
        )
        .route(
            "/admin/settings",
            get(crud::settings_page).post(crud::settings_post),
        )
        .route("/admin/environments", get(crud::environments_list))
        .route(
            "/admin/environments/new",
            get(crud::environment_new).post(crud::environment_create),
        )
        .route(
            "/admin/environments/{id}",
            get(crud::environment_edit).post(crud::environment_update),
        )
        .route(
            "/admin/environments/{id}/sync",
            post(crud::environment_sync_now),
        )
        .route(
            "/admin/environments/{id}/delete",
            post(crud::environment_delete),
        )
        .route("/admin/agents", get(crud::agents_list))
        .route("/admin/machines", post(crud::machine_create))
        .route("/admin/machines/{id}/delete", post(crud::machine_delete))
        .route(
            "/admin/agents/new",
            get(crud::agent_new).post(crud::agent_create),
        )
        .route(
            "/admin/agents/{id}",
            get(crud::agent_edit).post(crud::agent_update),
        )
        .route("/admin/agents/restore", post(crud::restore_agents))
        .route("/admin/agents/{id}/delete", post(crud::agent_delete))
        .route(
            "/admin/agents/{id}/toggle-enabled",
            post(crud::agent_toggle_enabled),
        )
        .route("/admin/agents/{id}/view", get(crud::agent_view))
        .route(
            "/admin/agents/{id}/upgrade",
            post(upgrade::agent_upgrade_start),
        )
        .route(
            "/admin/upgrade-jobs/{job_id}",
            get(upgrade::agent_upgrade_poll),
        )
        .route("/admin/service/restart", post(service::service_restart))
        .route("/admin/service/rollback", post(service::service_rollback))
        .route("/admin/service/upgrade", post(service::service_upgrade))
        .route(
            "/admin/service/upgrade-jobs/{job_id}",
            get(service::service_upgrade_poll),
        )
        .route(
            "/admin/service/check-updates",
            post(service::service_check_updates),
        )
        .route(
            "/admin/service/version-info",
            get(service::service_version_info),
        )
        .route("/admin/providers", get(crud::providers_list))
        .route(
            "/admin/providers/new",
            get(crud::provider_new).post(crud::provider_create),
        )
        .route(
            "/admin/providers/{id}",
            get(crud::provider_edit).post(crud::provider_update),
        )
        .route("/admin/providers/{id}/delete", post(crud::provider_delete))
        .route(
            "/admin/providers/{id}/toggle-enabled",
            post(crud::provider_toggle_enabled),
        )
        .route(
            "/admin/share-cards/{id}/select",
            post(crud::share_card_select),
        )
        .route(
            "/admin/share-cards/{id}/diagnostics",
            post(crud::diagnostics),
        )
        .route("/admin/targets", get(crud::targets_list))
        .route(
            "/admin/targets/new",
            get(crud::target_new).post(crud::target_create),
        )
        .route(
            "/admin/targets/{id}",
            get(crud::target_edit).post(crud::target_update),
        )
        .route("/admin/targets/{id}/delete", post(crud::target_delete))
        .route_layer(middleware::from_fn_with_state(web.clone(), admin_auth_mw));

    let public = Router::new()
        .route(
            "/login",
            get(auth_pages::login_page).post(auth_pages::login_post),
        )
        .route(
            "/admin/login",
            get(auth_pages::login_page).post(auth_pages::login_post),
        )
        .route("/logout", post(auth_pages::logout_post))
        .route("/admin/logout", post(auth_pages::logout_post))
        .route("/assets/{*path}", get(assets::serve))
        .route("/favicon.svg", get(assets::favicon));

    public
        .merge(admin)
        .route_layer(middleware::from_fn_with_state(
            web.clone(),
            security_headers_mw,
        ))
        .with_state(web)
}

// ---------------------------------------------------------------------------
// Middleware
// ---------------------------------------------------------------------------

/// Admin authentication gate, per PLAN §12/S1.6:
/// - fully open unless `--admin-password` was given at startup;
/// - the session cookie must map to a live in-memory session;
/// - sessions flagged `must_change_password` are confined to the forced
///   password-change page;
/// - htmx requests get `HX-Redirect` instead of a plain 303 so the client
///   performs a full navigation.
async fn admin_auth_mw(
    State(state): State<WebState>,
    mut request: Request,
    next: Next,
) -> Response {
    // Open mode: no startup password was given, so the admin panel is fully
    // public. Handlers that extract a SessionToken receive a sentinel so the
    // extractor never fails; the token is never validated against anything.
    if !state.app.config.auth_enabled() {
        request.extensions_mut().insert(SessionToken(String::new()));
        return AUTH_ENABLED.scope(false, next.run(request)).await;
    }

    let htmx = request.headers().contains_key("hx-request");
    let api = request.uri().path().starts_with("/admin/api/");
    let denied = || {
        if api {
            (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({"error":"login_required"})),
            )
                .into_response()
        } else {
            login_redirect(htmx)
        }
    };
    let token = cookie_value(request.headers(), auth::SESSION_COOKIE_NAME).map(str::to_owned);
    let now_secs = util::now_millis() / 1000;

    let snapshot = {
        let sessions = state.app.sessions.read().await;
        token.as_deref().and_then(|t| {
            sessions
                .get(t)
                .map(|s| (t.to_string(), s.created_at, s.must_change_password))
        })
    };

    let Some((token, created_at, must_change_password)) = snapshot else {
        return denied();
    };

    if auth::session_expired(created_at, now_secs) {
        state.app.sessions.write().await.remove(&token);
        return denied();
    }

    let path = request.uri().path().to_string();
    if must_change_password && !path.starts_with("/admin/password") {
        if api {
            return denied();
        }
        return redirect_or_hx(htmx, "/admin/password");
    }

    request.extensions_mut().insert(SessionToken(token));
    AUTH_ENABLED.scope(true, next.run(request)).await
}

/// Enforce same-origin browser writes independently of login mode.
async fn security_headers_mw(
    State(_state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() == axum::http::Method::POST {
        let headers = request.headers();
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        let foreign = headers.get(header::ORIGIN).is_some_and(|raw| {
            let Ok(url) = url::Url::parse(raw.to_str().unwrap_or("")) else {
                return true;
            };
            !matches!(url.scheme(), "http" | "https")
                || !host.is_some_and(|authority| {
                    url::Url::parse(&format!("{}://{}", url.scheme(), authority))
                        .is_ok_and(|expected| expected.origin() == url.origin())
                })
        });
        if foreign
            || headers
                .get("sec-fetch-site")
                .is_some_and(|v| v == "cross-site")
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let console = request.uri().path().starts_with("/admin/api");
    let mut response = next.run(request).await;
    if console {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    }
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; \
         font-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'self'"
            .parse()
            .expect("static CSP header is valid"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        "same-origin".parse().expect("static header is valid"),
    );
    response
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Read one cookie from the Cookie header without a cookie crate.
pub(crate) fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

fn redirect_or_hx(htmx: bool, location: &str) -> Response {
    if htmx {
        // htmx honours HX-Redirect on otherwise empty 200 responses and
        // performs a full page navigation.
        let mut response = ().into_response();
        if let Ok(value) = location.parse() {
            response
                .headers_mut()
                .insert(header::HeaderName::from_static("hx-redirect"), value);
        }
        response
    } else {
        Redirect::to(location).into_response()
    }
}

fn login_redirect(htmx: bool) -> Response {
    redirect_or_hx(htmx, "/login")
}

/// Client IP extractor: TCP peer from `ConnectInfo` when present, upgraded to
/// the configured client-IP header only when the peer is a trusted proxy
/// (PLAN §10.7/§13.2). Falls back to 0.0.0.0 when the integration layer does
/// not install connection info; throttling still works, it just groups
/// everyone together.
#[derive(Clone, Copy, Debug)]
pub struct ClientIp(pub IpAddr);

impl FromRequestParts<WebState> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &WebState,
    ) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<std::net::SocketAddr>>()
            .map(|ci| ci.0.ip());
        let mut ip = peer.unwrap_or(IpAddr::from([0, 0, 0, 0]));
        if let Some(peer_ip) = peer {
            let trusted = state
                .app
                .config
                .trusted_nets()
                .iter()
                .any(|net| net.contains(&peer_ip));
            let header_name = state.app.config.client_ip_header.trim();
            if trusted && !header_name.is_empty() {
                if let Some(v) = parts.headers.get(header_name).and_then(|v| v.to_str().ok()) {
                    if let Some(first) = v.split(',').next() {
                        if let Ok(parsed) = first.trim().parse::<IpAddr>() {
                            ip = parsed;
                        }
                    }
                }
            }
        }
        Ok(ClientIp(ip))
    }
}

/// Write one audit_log row. Best-effort by design: audit failure never blocks
/// the admin action it describes (PLAN §12 lists what must be logged, not a
/// hard transactional coupling), so errors are traced and dropped.
pub(crate) async fn audit(state: &WebState, ip: ClientIp, action: &str, detail: &str) {
    let action = action.to_string();
    let detail = detail.to_string();
    let ip_text = ip.0.to_string();
    let now = util::now_millis();
    let result = state
        .app
        .db(move |conn| {
            conn.execute(
                "INSERT INTO audit_log (at, actor_ip, action, detail) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![now, ip_text, action, detail],
            )?;
            Ok(())
        })
        .await;
    if let Err(e) = result {
        tracing::warn!(error = %e, "audit log write failed");
    }
}

/// Render an askama template into an HTML response.
pub(crate) fn render<T: askama::Template>(tpl: &T) -> Result<Html<String>, WebError> {
    let body = tpl.render().map_err(|e| WebError::internal(e.into()))?;
    Ok(Html(body))
}

/// Uniform error type for web handlers: renders the error page template with
/// a status-appropriate message and never leaks internals on 500s.
pub enum WebError {
    Conflict(String),
    NotFound(String),
    BadRequest(String),
    Internal(anyhow::Error),
}

impl WebError {
    pub(crate) fn internal(e: anyhow::Error) -> Self {
        WebError::Internal(e)
    }

    pub(crate) fn not_found(what: impl Into<String>) -> Self {
        WebError::NotFound(what.into())
    }

    pub(crate) fn bad_request(what: impl Into<String>) -> Self {
        WebError::BadRequest(what.into())
    }
}

impl From<anyhow::Error> for WebError {
    fn from(e: anyhow::Error) -> Self {
        WebError::Internal(e)
    }
}

#[derive(askama::Template)]
#[template(path = "web/error.html")]
struct ErrorPage {
    asset_version: &'static str,
    status: u16,
    heading: String,
    message: String,
}

impl WebError {
    fn details(self) -> (StatusCode, String, String) {
        let (status, heading, detail, log) = match self {
            WebError::NotFound(m) => (
                StatusCode::NOT_FOUND,
                "没找到 / Not found".to_string(),
                m,
                None,
            ),
            WebError::Conflict(m) => (StatusCode::CONFLICT, "请刷新页面".into(), m, None),
            WebError::BadRequest(m) => (
                StatusCode::BAD_REQUEST,
                "请求有误 / Bad request".to_string(),
                m,
                None,
            ),
            WebError::Internal(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "内部错误 / Internal error".to_string(),
                "服务端处理出错，详情见日志。".to_string(),
                Some(e),
            ),
        };
        if let Some(e) = log {
            tracing::error!(error = %e, "web handler failed");
        }
        (status, heading, detail)
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let (status, heading, detail) = self.details();
        let page = ErrorPage {
            asset_version: ASSET_VERSION,
            status: status.as_u16(),
            heading,
            message: detail,
        };
        match page.render() {
            Ok(html) => (status, Html(html)).into_response(),
            Err(_) => (status, "error").into_response(),
        }
    }
}

/// Small helper for query-string driven flash toasts after POST-redirect-GET.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct FlashQuery {
    pub page: Option<u32>,
    pub q: Option<String>,
    pub saved: Option<String>,
}

impl FlashQuery {
    pub(crate) fn toast(&self, text: &str) -> String {
        if self.saved.is_some() {
            text.to_string()
        } else {
            String::new()
        }
    }
}

/// Format a unix-millis timestamp as a short Chinese relative time.
pub(crate) fn rel_time(millis: i64, now: i64) -> String {
    if millis <= 0 {
        return String::new();
    }
    let delta = now - millis;
    if delta < 0 {
        return util::format_time(millis, 0);
    }
    let secs = delta / 1000;
    if secs < 60 {
        return "刚刚".to_string();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{} 分钟前", mins);
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{} 小时前", hours);
    }
    let days = hours / 24;
    if days < 30 {
        return format!("{} 天前", days);
    }
    util::format_date(millis, 0)
}

/// Human short duration for a millisecond span.
pub(crate) fn duration_text(ms: Option<i64>) -> String {
    let Some(ms) = ms else { return String::new() };
    if ms < 1000 {
        format!("{}ms", ms)
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// CSS class and icon/label pieces for a cell or step status. Centralised so
/// every page paints one status the same way (PLAN §9.8 status table).
pub(crate) fn status_class(status: crate::models::CellStatus) -> &'static str {
    use crate::models::CellStatus::*;
    match status {
        Pass => "st-pass",
        Partial => "st-partial",
        Fail => "st-fail",
        Error => "st-error",
        Running => "st-running",
        Queued => "st-muted",
        Cancelled => "st-muted",
    }
}

pub(crate) fn status_icon(status: crate::models::CellStatus) -> &'static str {
    use crate::models::CellStatus::*;
    match status {
        Pass => "✓",
        Partial => "◐",
        Fail => "✕",
        Error => "?",
        Running => "●",
        Queued => "·",
        Cancelled => "⊘",
    }
}

pub(crate) fn step_status_class(status: crate::models::StepStatus) -> &'static str {
    use crate::models::StepStatus::*;
    match status {
        Pass => "st-pass",
        Fail => "st-fail",
        Error => "st-error",
        Skipped => "st-muted",
        Cancelled => "st-muted",
    }
}

pub(crate) fn step_dot_class(status: crate::models::StepStatus) -> &'static str {
    use crate::models::StepStatus::*;
    match status {
        Pass => "dot-pass",
        Fail => "dot-fail",
        Error => "dot-error",
        Skipped => "dot-skip",
        Cancelled => "dot-skip",
    }
}

// ---------------------------------------------------------------------------
// Render + flow smoke tests: memory database, seeded presets, full auth flow
// ---------------------------------------------------------------------------

/// SSE stream of run lifecycle events for live admin UI updates.
pub(crate) async fn sse_events(State(state): State<WebState>) -> impl axum::response::IntoResponse {
    use axum::response::sse::{Event, Sse};
    use futures_util::stream::StreamExt;
    let rx = state.app.events.subscribe();
    let events = Box::pin(
        tokio_stream::wrappers::BroadcastStream::new(rx)
            .filter_map(|msg| async move { msg.ok() })
            .map(|payload| Ok::<Event, std::convert::Infallible>(Event::default().data(payload))),
    );
    // An SSE response never completes on its own, so an open admin tab would
    // pin graceful shutdown forever. Ending the stream as soon as shutdown is
    // requested lets connections drain; browsers simply reconnect if the
    // process is actually reloading rather than exiting.
    let shutdown = state.app.shutdown.clone();
    let stream =
        futures_util::stream::unfold((events, shutdown), |(mut events, shutdown)| async move {
            tokio::select! {
                _ = shutdown.cancelled() => None,
                item = events.next() => item.map(|event| (event, (events, shutdown))),
            }
        });
    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(std::time::Duration::from_secs(25))
            .text("ping"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::{seed, Config};
    use axum::body::Body;
    use axum::http::Request;
    use axum::Json;
    use serde_json::{json, Value};

    use tower::ServiceExt;

    struct Harness {
        router: Router,
        state: Arc<AppState>,
        _dir: tempfile::TempDir,
    }

    const TEST_PASSWORD: &str = "test-startup-password";

    fn harness() -> Harness {
        harness_with(None)
    }

    /// Harness with authentication enabled, as if `--admin-password` had been
    /// given at startup: the password hash is installed exactly like main.rs
    /// does it (no forced change, no bootstrap file).
    fn authed_harness() -> Harness {
        harness_with(Some(TEST_PASSWORD))
    }

    fn harness_with(admin_password: Option<&str>) -> Harness {
        harness_seeded(admin_password, true)
    }

    /// Harness without the pre-seeded environment: the single-Router gate
    /// rejects creation while one exists, so creation-flow tests need a
    /// world where connecting the first Router is still possible.
    fn authed_harness_no_env() -> Harness {
        harness_seeded(Some(TEST_PASSWORD), false)
    }

    fn harness_seeded(admin_password: Option<&str>, seed_env: bool) -> Harness {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open_memory().expect("memory db");
        let now = util::now_millis();
        db.with(|conn| {
            seed::seed_if_empty(conn, now)?;
            if !seed_env {
                return Ok(());
            }
            crate::store::insert_environment(
                conn,
                &crate::models::Environment {
                    id: 0,
                    slug: "test".to_string(),
                    name: "测试环境".to_string(),
                    router_url: "https://router.example.com".to_string(),
                    admin_email: String::new(),
                    default_base_url: String::new(),
                    default_api_key: String::new(),
                    read_token: String::new(),
                    allow_inference: true,
                    public: false,
                    public_title: String::new(),
                    public_title_en: String::new(),
                    revision: 0,
                    notes: String::new(),
                    sort_order: 0,
                },
                now,
            )?;
            Ok(())
        })
        .expect("seed");
        if let Some(pw) = admin_password {
            db.with(|conn| auth::install_startup_password(conn, pw))
                .expect("install startup password");
        }
        let config = Config {
            listen: "127.0.0.1:0".to_string(),
            data_dir: dir.path().to_path_buf(),
            public_base_url: String::new(),
            trusted_proxies: String::new(),
            client_ip_header: String::new(),
            admin_password: admin_password.unwrap_or_default().to_string(),
            password_in_db: false,
        };
        let orch_dir = tempfile::tempdir().expect("orch tempdir");
        let orch_db = crate::db::Db::open(&orch_dir.path().join("orch.db")).expect("orch db");
        let orchestrator = std::sync::Arc::new(crate::runner::orchestrator::Orchestrator::new(
            std::sync::Arc::new(orch_db),
            orch_dir.path().to_path_buf(),
            crate::runner::orchestrator::OrchestratorConfig::default(),
        ));
        std::mem::forget(orch_dir);
        let state = AppState::new(
            db,
            config,
            orchestrator,
            tokio::sync::broadcast::channel(16).0,
        );
        let router = router(state.clone());
        Harness {
            router,
            state,
            _dir: dir,
        }
    }

    async fn body_string(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body bytes");
        String::from_utf8_lossy(&bytes).to_string()
    }

    fn get(
        router: &Router,
        path: &str,
        cookie: Option<&str>,
    ) -> impl std::future::Future<Output = Response> {
        let mut builder = Request::builder().method("GET").uri(path);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        let request = builder.body(Body::empty()).expect("request");
        let router = router.clone();
        async move { router.oneshot(request).await.expect("response") }
    }

    async fn post_form(router: &Router, path: &str, form: &str, cookie: Option<&str>) -> Response {
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/x-www-form-urlencoded");
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        let request = builder.body(Body::from(form.to_string())).expect("request");
        router.clone().oneshot(request).await.expect("response")
    }

    #[tokio::test]
    async fn service_actions_return_json_when_maintenance_is_blocked() {
        let h = harness();
        let import = h.state.import_lock.lock().await;
        for action in ["upgrade", "restart", "rollback"] {
            let res = post_form(&h.router, &format!("/admin/service/{action}"), "", None).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            assert_eq!(res.headers()["content-type"], "application/json");
            let body: Value = serde_json::from_str(&body_string(res).await).unwrap();
            assert!(body["error"].as_str().unwrap().contains("同步"));
        }
        drop(import);
        h.state
            .service_action
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let res = post_form(&h.router, "/admin/service/upgrade", "", None).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(body_string(res).await.contains("已有服务操作"));
        let res = get(&h.router, "/admin/service/upgrade-jobs/missing", None).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(res.headers()["content-type"], "application/json");
    }

    fn cookie_from(response: &Response) -> String {
        let raw = response
            .headers()
            .get("set-cookie")
            .expect("set-cookie header")
            .to_str()
            .expect("utf8 cookie");
        raw.split(';').next().expect("cookie pair").to_string()
    }

    /// Drive the authentication story through the real middleware and
    /// handlers with a startup password: redirect → login → dashboard,
    /// then spot-check every other page renders. There is no forced
    /// password change: the operator chose the password.
    #[tokio::test]
    async fn zen_drawer_exposes_separate_results_and_only_previews_history() {
        let h = harness();
        h.state
            .db
            .with(|conn| {
                conn.execute_batch(
                    "
                INSERT INTO providers(key,name,provider_type,created_at,updated_at) VALUES('test-zen','Zen','opencode_zen',0,0);
                UPDATE agents SET enabled=1 WHERE key='codex';
                INSERT INTO targets(environment_id,provider_id,share_id,base_url,api_key,protocols,model_responses,updated_at)
                  SELECT 1,id,'s','https://example.test','mock','responses','test-model',0 FROM providers WHERE key='test-zen';
                INSERT INTO runs(id,environment_id,scope,scenarios,trigger,status,created_at) VALUES
                    (40,1,'','basic','manual','done',0),(42,1,'','basic','manual','done',1);
                INSERT INTO cell_results(id,run_id,environment_id,agent_id,provider_id,status,created_at,protocol,model,cli_mode,judgement_version)
                SELECT r.id,r.id,1,a.id,p.id,'error',0,'responses','test-model',
                    CASE WHEN r.id=40 THEN 'default' ELSE 'recommended' END,CASE WHEN r.id=40 THEN 1 ELSE 2 END
                FROM agents a, providers p, runs r WHERE a.key='codex' AND p.key='test-zen' AND r.id IN(40,42);",
                )?;
                conn.execute("UPDATE cell_results SET share_id='s',started_at=1,finished_at=6000 WHERE id=40", [])?;
                conn.execute(
                    "INSERT INTO scenario_results(cell_result_id,scenario,status,reason_code,stdout_excerpt,created_at)
                    VALUES(40,'basic','error','agent_error',?1,0)",
                    [r#"{"type":"turn.failed","error":{"message":"hosted web_search","status":400}}"#],
                )?;
                conn.execute(
                    "INSERT INTO scenario_results(cell_result_id,scenario,status,reason_code,warning_count,metadata_warning_count,process_count,created_at)
                    VALUES(42,'basic','pass','ok',1,1,1,1)",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let path = "/admin/cells/test/codex/test-zen";
        let detail = body_string(get(&h.router, "/admin/runs/40", None).await).await;
        assert!(detail.contains("run=40") && detail.contains("recommended=false"));
        let older = body_string(get(&h.router, &format!("{path}?run=40"), None).await).await;
        assert!(
            older.contains("只读复核 v2")
                && older.contains("http_400")
                && older.contains("agent_error")
                && older.contains("review=true")
                && older.contains("test-model")
        );
        let offline =
            body_string(get(&h.router, &format!("{path}?run=40&review=true"), None).await).await;
        assert!(offline.contains("未能核对当前 Router 日志") && offline.contains("agent_error"));
        let latest =
            body_string(get(&h.router, &format!("{path}?recommended=true"), None).await).await;
        assert!(
            latest.contains("模型元数据回退 1 次")
                && latest.contains("运行推荐连接")
                && !latest.contains("http_400")
        );
        h.state
            .db
            .with(|conn| {
                assert_eq!(
                    conn.query_row(
                        "SELECT reason_code FROM scenario_results WHERE cell_result_id=40",
                        [],
                        |r| r.get::<_, String>(0)
                    )?,
                    "agent_error"
                );
                Ok(())
            })
            .unwrap();
    }

    #[tokio::test]
    async fn auth_mode_flow_and_page_smoke() {
        let h = authed_harness();

        // 1. Unauthenticated /admin redirects to /login.
        let response = get(&h.router, "/admin", None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("/login")
        );

        // 2. A native form POST must keep a non-null same-origin Origin.
        let response = get(&h.router, "/login", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["referrer-policy"], "same-origin");
        let body = body_string(response).await;
        assert!(
            body.contains("password"),
            "login form renders: {}",
            &body[..200.min(body.len())]
        );

        // 3. Wrong password is a generic 401.
        let response = post_form(&h.router, "/login", "password=wrong-password", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // 4. Correct startup password sets the cookie and heads straight
        //    for the panel — password-only authentication, no second factor.
        let form = format!("password={}", urlencoding(TEST_PASSWORD));
        let response = post_form(&h.router, "/login", &form, None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "login redirects");
        let cookie = cookie_from(&response);
        assert!(cookie.starts_with(auth::SESSION_COOKIE_NAME));
        let location = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(location, "/admin");

        // 5. The session reaches the panel immediately; the retired TOTP
        //    route is gone rather than redirecting anywhere.
        let response = get(&h.router, "/admin/matrix", Some(&cookie)).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "panel reachable right after login"
        );
        let response = get(&h.router, "/admin/totp", Some(&cookie)).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "totp route removed"
        );

        // 8. Fully authenticated: every page renders. Assert status and that
        // the HTML shell actually made it out.
        let pages = [
            "/admin/matrix",
            "/admin/runs",
            "/admin/agents",
            "/admin/providers",
            "/admin/environments",
            "/admin/environments/new",
            "/admin/settings",
        ];
        for path in pages {
            let response = get(&h.router, path, Some(&cookie)).await;
            let status = response.status();
            let body = body_string(response).await;
            assert!(
                status == StatusCode::OK,
                "{} renders 200, got {} — {}",
                path,
                status,
                &body[..200.min(body.len())]
            );
            assert!(body.contains("<html"), "{} renders the html shell", path);
        }

        for (path, location) in [
            ("/admin/audits", "/admin/runs#audit"),
            ("/admin/targets", "/admin/providers"),
            (
                "/admin/targets?provider=claude-oauth",
                "/admin/providers?provider=claude-oauth",
            ),
        ] {
            let response = get(&h.router, path, Some(&cookie)).await;
            assert_eq!(
                response.status(),
                StatusCode::SEE_OTHER,
                "{} redirects",
                path
            );
            assert_eq!(
                response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok()),
                Some(location),
                "{} redirect target",
                path
            );
        }

        // 9. Edit pages render for the seeded rows.
        let (agent_id, _provider_id) = h
            .state
            .db
            .with(|conn| {
                let agent = crate::store::list_agents(conn)?
                    .into_iter()
                    .next()
                    .expect("seeded agent");
                let provider = crate::store::list_providers(conn)?
                    .into_iter()
                    .next()
                    .expect("seeded provider");
                Ok((agent.id, provider.id))
            })
            .expect("ids");
        // The agent detail route now serves the read-only fragment (editing is
        // scan-managed), so only the environment edit page renders here.
        for path in ["/admin/environments/1".to_string()] {
            let response = get(&h.router, &path, Some(&cookie)).await;
            assert_eq!(response.status(), StatusCode::OK, "{} renders", path);
        }

        // The read-only agent fragment renders for the modal.
        let response = get(
            &h.router,
            &format!("/admin/agents/{agent_id}/view"),
            Some(&cookie),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "agent view fragment renders"
        );
        let body = body_string(response).await;
        assert!(body.contains("aview-grid"), "view fragment structure");
        assert!(body.contains("启动参数模板"), "template sections visible");

        // Manual agent creation/editing is rejected outright.
        let response = get(&h.router, "/admin/agents/new", Some(&cookie)).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "agent creation forbidden"
        );
        let response = post_form(
            &h.router,
            &format!("/admin/agents/{agent_id}"),
            "name=x",
            Some(&cookie),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "agent editing forbidden"
        );
        let body = body_string(response).await;
        assert!(
            body.contains("扫描自动接入"),
            "rejection explains scan management"
        );

        // 10. The cell drawer fragment and run detail render too.
        let (agent_key, provider_key) = h
            .state
            .db
            .with(|conn| {
                let agent = crate::store::list_agents(conn)?
                    .into_iter()
                    .next()
                    .expect("seeded agent");
                let provider = crate::store::list_providers(conn)?
                    .into_iter()
                    .next()
                    .expect("seeded provider");
                Ok((agent.key, provider.key))
            })
            .expect("keys");
        let drawer_path = format!("/admin/cells/test/{}/{}", agent_key, provider_key);
        let response = get(&h.router, &drawer_path, Some(&cookie)).await;
        let status = response.status();
        let body = body_string(response).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "cell drawer renders: {}",
            &body[..200.min(body.len())]
        );
        assert!(body.contains("drawer"), "drawer fragment markup present");

        let now = util::now_millis();
        h.state
            .db
            .with(|conn| {
                conn.execute(
                    "INSERT INTO runs (environment_id, scope, scenarios, trigger, status, total, completed, router_version, note, created_at)
                     VALUES (1, 'all', 'basic', 'manual', 'done', 0, 0, '', '', ?1)",
                    rusqlite::params![now],
                )?;
                Ok(())
            })
            .expect("insert run");
        let response = get(&h.router, "/admin/runs/1", Some(&cookie)).await;
        let status = response.status();
        let body = body_string(response).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "run detail renders: {}",
            &body[..200.min(body.len())]
        );

        // 11. Static assets serve with the right content type.
        let response = get(&h.router, "/assets/style.css", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("text/css"), "css content type: {}", ct);
        let response = get(&h.router, "/assets/htmx.min.js", None).await;
        assert_eq!(response.status(), StatusCode::OK, "htmx asset serves");
    }

    /// Open mode (no --admin-password): the whole panel — including POSTs —
    /// is reachable without a cookie. Cross-site writes are still rejected.
    #[tokio::test]
    async fn open_mode_full_access_without_credentials() {
        let h = harness();

        // /login itself is out of the way.
        let response = get(&h.router, "/login", None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("/admin")
        );

        // /admin lands on the matrix via redirect (the dashboard is gone).
        let response = get(&h.router, "/admin", None).await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "/admin redirects to the matrix"
        );

        // Every admin page renders without any cookie.
        for path in [
            "/admin/matrix",
            "/admin/runs",
            "/admin/settings",
            "/admin/agents",
        ] {
            let response = get(&h.router, path, None).await;
            let status = response.status();
            let body = body_string(response).await;
            assert!(
                status == StatusCode::OK,
                "open mode {} renders 200, got {} — {}",
                path,
                status,
                &body[..160.min(body.len())]
            );
        }

        // Allow local clients without Origin and reject cross-origin browser writes.
        let response = post_form(&h.router, "/admin/settings",
            "concurrency=2&daily_invocation_budget=200&retry_on_error=1&retry_backoff_secs=300&s_basic=on&s_tool=on&paused=off&stale_after_days=7&keep_sandboxes=failed&artifact_retention_days=14&min_free_disk_mb=1024&public_base_url=&default_public_env=test&display_utc_offset_minutes=480&public_rate_limit_per_min=30&embed_default_lang=zh&embed_frame_ancestors=&schedule=off&version_check_interval_mins=60&webhook_url=&contract_source_url=",
            None).await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "open mode settings POST works"
        );

        let evil = Request::builder()
            .method("POST")
            .uri("/admin/settings")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "http://evil.example")
            .header("host", "anything-else:8790");
        let request = evil.body(Body::from("concurrency=3&daily_invocation_budget=200&retry_on_error=1&retry_backoff_secs=300&s_basic=on&s_tool=on&paused=off&stale_after_days=7&keep_sandboxes=failed&artifact_retention_days=14&min_free_disk_mb=1024&public_base_url=&default_public_env=test&display_utc_offset_minutes=480&public_rate_limit_per_min=30&embed_default_lang=zh&embed_frame_ancestors=&schedule=off&version_check_interval_mins=60&webhook_url=&contract_source_url=")).expect("request");
        let response = h.router.clone().oneshot(request).await.expect("response");
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "reject foreign browser writes"
        );

        // The forced-flow pages are meaningless and step aside; the retired
        // TOTP route does not exist at all anymore.
        let response = get(&h.router, "/admin/password", None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let response = get(&h.router, "/admin/totp", None).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "totp route removed"
        );
    }

    /// Regression: an open SSE stream must not pin the process. The events
    /// stream ends when the shared shutdown token fires, so hyper's graceful
    /// drain can complete and Ctrl+C actually exits. Without the shutdown
    /// select in `sse_events` the body read below would hang forever.
    #[tokio::test]
    async fn sse_stream_ends_when_shutdown_is_cancelled() {
        let h = harness();
        let response = get(&h.router, "/admin/events", None).await;
        assert_eq!(response.status(), StatusCode::OK);

        h.state.shutdown.cancel();
        let drained = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), 1 << 20),
        )
        .await;
        assert!(
            drained.is_ok(),
            "SSE body must complete once shutdown is requested"
        );
    }

    /// `url` crate form-encoding for the password, enough for the generated
    /// alphanumeric alphabet but correct for anything.
    fn urlencoding(value: &str) -> String {
        value
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
                    (b as char).to_string()
                } else {
                    format!("%{:02X}", b)
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn logout_clears_session_and_cookie() {
        let h = authed_harness();
        let form = format!("password={}", urlencoding(TEST_PASSWORD));
        let response = post_form(&h.router, "/login", &form, None).await;
        let cookie = cookie_from(&response);

        let response = post_form(&h.router, "/logout", "", Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let cleared = response
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(cleared.contains("Max-Age=0"), "cookie cleared: {}", cleared);

        // The old cookie no longer authenticates.
        let response = get(&h.router, "/admin", Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("/login")
        );
    }

    /// Login, returning a cookie that reaches the whole admin panel.
    /// Needs an authed harness.
    async fn fully_authenticated_cookie(h: &Harness) -> String {
        let form = format!("password={}", urlencoding(TEST_PASSWORD));
        let response = post_form(&h.router, "/login", &form, None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "login succeeds");
        cookie_from(&response)
    }

    #[tokio::test]
    async fn crud_roundtrip_smoke() {
        let h = authed_harness();
        let cookie = fully_authenticated_cookie(&h).await;

        // Single-Router product rule: with the seeded environment present,
        // a second connection is rejected rather than created.
        let response = post_form(
            &h.router,
            "/admin/environments/new",
            "name=生产&slug=prod&sort_order=1&allow_inference=on&router_url=https%3A%2F%2Fr.example.com",
            Some(&cookie),
        )
        .await;
        let body = body_string(response).await;
        assert!(
            body.contains("只支持一个 Router"),
            "second environment rejected by the gate"
        );
        let env_count: i64 = h
            .state
            .db
            .with(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM environments", [], |r| r.get(0))?))
            .expect("count");
        assert_eq!(env_count, 1, "gate keeps the single environment");

        // Settings round-trip: post the whole form, then the values stick.
        // paused is matrix-owned runtime state, so set it the way the matrix
        // would before proving the settings save leaves it alone.
        h.state
            .db
            .with(|conn| crate::store::set_setting(conn, "paused", "true"))
            .expect("seed matrix-owned paused state");
        let response = post_form(
            &h.router,
            "/admin/settings",
            "concurrency=2&daily_invocation_budget=200&retry_on_error=1&retry_backoff_secs=300\
             &s_basic=on&s_tool=on&paused=off&stale_after_days=7&keep_sandboxes=failed\
             &artifact_retention_days=14&min_free_disk_mb=1024&public_base_url=\
             &default_public_env=test&display_utc_offset_minutes=480&public_rate_limit_per_min=30\
             &embed_default_lang=zh&embed_frame_ancestors=&schedule=off&version_check_interval_mins=60\
             &webhook_url=&contract_source_url=",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "settings saved");
        // The two remaining knobs stick; everything else is pinned to its
        // default no matter what the POST body carried.
        let stored: String = h
            .state
            .db
            .with(|conn| {
                Ok(crate::store::get_setting(conn, "default_public_env")?.unwrap_or_default())
            })
            .expect("read back");
        assert_eq!(stored, "test", "default_public_env persists");
        let pinned: String = h
            .state
            .db
            .with(|conn| {
                Ok(crate::store::get_setting(conn, "artifact_retention_days")?.unwrap_or_default())
            })
            .expect("read back");
        assert_eq!(pinned, "", "unrelated settings remain absent");
        let paused_stored: String = h
            .state
            .db
            .with(|conn| Ok(crate::store::get_setting(conn, "paused")?.unwrap_or_default()))
            .expect("read back");
        assert_eq!(
            paused_stored, "true",
            "paused is matrix-owned runtime state, never reset by settings saves"
        );

        // Audit rows exist for everything the flow did.
        let audits: i64 = h
            .state
            .db
            .with(|conn| {
                let n: i64 = conn.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0))?;
                Ok(n)
            })
            .expect("audit count");
        assert!(
            audits >= 2,
            "login + settings writes audited, got {}",
            audits
        );

        let response = post_form(&h.router, "/admin/environments/1/sync", "", Some(&cookie)).await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "failed manual sync returns to merged page"
        );
        assert_eq!(
            response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("/admin/providers?sync_failed=1")
        );
        let sync_status: String = h
            .state
            .db
            .with(|conn| {
                Ok(
                    crate::store::get_setting(conn, "router_last_sync_status.1")?
                        .unwrap_or_default(),
                )
            })
            .expect("sync status");
        assert_eq!(sync_status, "error");
        let response = get(&h.router, "/admin/providers?sync_failed=1", Some(&cookie)).await;
        let body = body_string(response).await;
        assert!(
            body.contains("Router 重新获取失败"),
            "failure notice renders"
        );
    }

    async fn mock_router_register(Json(body): Json<Value>) -> Json<Value> {
        assert_eq!(body["protocolEpoch"], crate::router_client::PROTOCOL_EPOCH);
        assert_eq!(body["kind"], "service");
        assert!(body["signature"].as_str().is_some_and(|s| !s.is_empty()));
        Json(json!({"authDeviceId":"device-test"}))
    }

    async fn mock_router_login(Json(body): Json<Value>) -> Json<Value> {
        assert_eq!(body["email"], "admin@example.com");
        assert_eq!(body["password"], "router-secret");
        assert_eq!(body["authDeviceId"], "device-test");
        assert!(body["signature"].as_str().is_some_and(|s| !s.is_empty()));
        Json(json!({"accessToken":"access-test","refreshToken":"refresh-test"}))
    }

    async fn mock_router_refresh(Json(body): Json<Value>) -> Json<Value> {
        let next = match body["refreshToken"].as_str() {
            Some("refresh-test") => "refresh-rotated",
            Some("refresh-rotated") => "refresh-rotated-2",
            other => panic!("unexpected refresh token: {:?}", other),
        };
        Json(json!({"accessToken":"access-test","refreshToken":next}))
    }

    async fn mock_router_api_token() -> Json<Value> {
        Json(json!({"apiToken":"user-api-token"}))
    }

    async fn mock_router_shares() -> Json<Value> {
        Json(json!({"shares":[
            {
                "shareId":"share-a",
                "shareName":"Share A",
                "canInvoke":true,
                "tunnelUrl":"https://share-a.example.com",
                "appType":"codex",
                "shareStatus":"active",
                "expiresAt":"2999-01-01T00:00:00Z",
                "isOnline":true,
                "description":"primary test share",
                "tokenLimit":5000000,
                "parallelLimit":4,
                "tokensUsed":1234567,
                "requestsCount":88,
                "activeRequests":1
            },
            {
                "shareId":"share-b",
                "shareName":"Share B",
                "canInvoke":true,
                "tunnelUrl":"https://share-b.example.com",
                "appType":"codex",
                "shareStatus":"active",
                "expiresAt":"2027-05-01T00:00:00Z",
                "isOnline":false,
                "tokenLimit":-1,
                "parallelLimit":-1,
                "tokensUsed":4200,
                "requestsCount":3,
                "activeRequests":0
            },
            {
                "shareId":"share-c",
                "shareName":"Share C Claude",
                "canInvoke":true,
                "tunnelUrl":"https://share-c.example.com",
                "appType":"claude",
                "shareStatus":"active",
                "expiresAt":"2999-01-01T00:00:00Z",
                "isOnline":true,
                "tokenLimit":-1,
                "parallelLimit":2,
                "tokensUsed":900,
                "requestsCount":2,
                "activeRequests":0
            }
        ]}))
    }

    async fn mock_router_routing() -> Json<Value> {
        Json(json!({"eligibleShares":[
            {
                "shareId":"share-a",
                "shareName":"Share A",
                "subdomain":"share-a",
                "directApiUrl":"https://share-a.example.com",
                "access":"owner",
                "apps":["codex"],
                "isOnline":true,
                "providerIdentity":{
                    "familyId":"family.openai_oauth",
                    "category":"subscription",
                    "displayName":"OpenAI",
                    "icon":"openai",
                    "iconColor":"#000000"
                },
                "appCapabilities":[{
                    "app":"codex",
                    "providerName":"Codex",
                    "providerType":"codex_oauth",
                    "models":[{"slot":"alias-model","actualModel":"upstream-model"}]
                }]
            },
            {
                "shareId":"share-b",
                "shareName":"Share B",
                "subdomain":"share-b",
                "directApiUrl":"https://share-b.example.com",
                "access":"shared",
                "apps":["codex"],
                "isOnline":false,
                "providerIdentity":{
                    "familyId":"family.openai_oauth",
                    "category":"subscription",
                    "displayName":"OpenAI",
                    "icon":"openai"
                },
                "appCapabilities":[{
                    "app":"codex",
                    "providerName":"Codex",
                    "providerType":"codex_oauth",
                    "models":[{"slot":"alias-b","actualModel":"upstream-b"}]
                }]
            },
            {
                "shareId":"share-c",
                "shareName":"Share C Claude",
                "subdomain":"share-c",
                "directApiUrl":"https://share-c.example.com",
                "access":"owner",
                "apps":["claude"],
                "isOnline":true,
                "providerIdentity":{
                    "familyId":"family.claude_oauth",
                    "category":"subscription",
                    "displayName":"Anthropic",
                    "icon":"claude",
                    "iconColor":"#D97757"
                },
                "appCapabilities":[{
                    "app":"claude",
                    "providerName":"Claude OAuth",
                    "providerType":"claude_oauth",
                    "modelPolicy":{"mode":"passthrough"},
                    "models":[],
                    "liveModelHealthStatus":{"model":"claude-haiku-4-5-20251001"}
                }]
            }
        ]}))
    }

    #[tokio::test]
    async fn environment_connect_import_end_to_end() {
        use axum::routing::{get as axum_get, post};
        let mock = axum::Router::new()
            .route("/v1/auth/devices/register", post(mock_router_register))
            .route("/v1/auth/password/login", post(mock_router_login))
            .route("/v1/auth/session/refresh", post(mock_router_refresh))
            .route("/v1/me/api-token", axum_get(mock_router_api_token))
            .route("/v1/me/shares", axum_get(mock_router_shares))
            .route("/v1/me/model-routing", axum_get(mock_router_routing));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });

        let h = authed_harness_no_env();
        let cookie = fully_authenticated_cookie(&h).await;
        let router_url = format!("http://{}", addr)
            .replace(':', "%3A")
            .replace('/', "%2F");
        let form = format!(
            "name=&slug=&sort_order=0&allow_inference=on&router_url={router_url}&admin_email=admin%40example.com&admin_password=router-secret&connect_import=1"
        );
        let response = post_form(&h.router, "/admin/environments/new", &form, Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::OK, "import report renders");
        let body = body_string(response).await;
        assert!(
            body.contains("Router 导入结果"),
            "report page: {}",
            body.chars().take(400).collect::<String>()
        );
        assert!(body.contains("share-a"));

        let (
            env_count,
            provider_count,
            target_count,
            card_count,
            api_key,
            read_token,
            device_secret,
            device_id,
            refresh_token,
            password_setting_hits,
            password_audit_hits,
        ) = h
            .state
            .db
            .with(|conn| {
                let env_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM environments WHERE slug='127'",
                    [],
                    |r| r.get(0),
                )?;
                let provider_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM providers WHERE provider_type='codex_oauth'",
                    [],
                    |r| r.get(0),
                )?;
                let target_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM targets WHERE share_id='share-a'",
                    [],
                    |r| r.get(0),
                )?;
                let card_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM share_cards WHERE share_id IN ('share-a','share-b')",
                    [],
                    |r| r.get(0),
                )?;
                let claude_card_model: String = conn.query_row(
                    "SELECT model_messages FROM share_cards WHERE share_id='share-c'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(
                    claude_card_model, "claude-haiku-4-5-20251001",
                    "passthrough claude share imports with its own probe test model"
                );
                let (api_key, read_token): (String, String) = conn.query_row(
                    "SELECT default_api_key, read_token FROM environments WHERE slug='127'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let device_secret =
                    crate::store::get_setting(conn, "router_device_secret.1")?.unwrap_or_default();
                let device_id =
                    crate::store::get_setting(conn, "router_device_id.1")?.unwrap_or_default();
                let refresh_token =
                    crate::store::get_setting(conn, "router_refresh_token.1")?.unwrap_or_default();
                let password_setting_hits: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM settings WHERE value LIKE '%router-secret%'",
                    [],
                    |r| r.get(0),
                )?;
                let password_audit_hits: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM audit_log WHERE detail LIKE '%router-secret%'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((
                    env_count,
                    provider_count,
                    target_count,
                    card_count,
                    api_key,
                    read_token,
                    device_secret,
                    device_id,
                    refresh_token,
                    password_setting_hits,
                    password_audit_hits,
                ))
            })
            .expect("database assertions");
        assert_eq!(env_count, 1);
        assert_eq!(
            provider_count, 1,
            "reuses the seeded codex_oauth provider instead of duplicating it"
        );
        assert_eq!(
            target_count, 0,
            "import never writes targets on its own anymore"
        );
        assert_eq!(card_count, 2, "every invokable codex share becomes a card");
        assert_eq!(api_key, "user-api-token");
        assert_eq!(read_token, "user-api-token");
        assert!(!device_secret.is_empty());
        assert_eq!(device_id, "device-test");
        assert_eq!(refresh_token, "refresh-test");
        assert_eq!(
            password_setting_hits + password_audit_hits,
            0,
            "Router password is never persisted or audited"
        );

        // Before any selection the providers page offers the cards but shows
        // the provider column as unselected. The default tab is the first
        // provider (in matrix order) that has any cards — here claude-oauth,
        // because the passthrough share-c still imports as a card.
        let response = get(&h.router, "/admin/providers", Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        for expected in [
            "Router 连接",
            "admin@example.com",
            "device-test",
            "重新获取并更新",
            "用于测试",
            "未选择",
            "Share C Claude",
            "claude-haiku-4-5-20251001",
        ] {
            assert!(
                body.contains(expected),
                "providers default tab contains {expected}: missing"
            );
        }
        let response = get(
            &h.router,
            "/admin/providers?provider=codex-oauth",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        for expected in ["Share A", "Share B", "alias-model", "离线"] {
            assert!(
                body.contains(expected),
                "codex tab contains {expected}: missing"
            );
        }

        // Clicking a card is what writes the target.
        let card_a_id: i64 = h
            .state
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT id FROM share_cards WHERE share_id='share-a'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .expect("share card a id");
        let response = post_form(
            &h.router,
            &format!("/admin/share-cards/{card_a_id}/select"),
            "",
            Some(&cookie),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "select redirects back to providers"
        );
        let (target_count, target_model, target_key) = h
            .state
            .db
            .with(|conn| {
                Ok((
                    conn.query_row(
                        "SELECT COUNT(*) FROM targets WHERE share_id='share-a'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )?,
                    conn.query_row(
                        "SELECT model_responses FROM targets WHERE share_id='share-a'",
                        [],
                        |r| r.get::<_, String>(0),
                    )?,
                    conn.query_row(
                        "SELECT api_key FROM targets WHERE share_id='share-a'",
                        [],
                        |r| r.get::<_, String>(0),
                    )?,
                ))
            })
            .expect("post-select target assertions");
        assert_eq!(target_count, 1, "selecting the card writes the target");
        assert_eq!(target_model, "alias-model");
        assert!(
            target_key.is_empty(),
            "selected target inherits the environment key, which apply_import set to the Router user token"
        );

        let response = get(
            &h.router,
            "/admin/providers?provider=codex-oauth",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(
            body.contains("测试中"),
            "selected card is marked as under test"
        );
        assert!(
            body.contains("1.2M / 5.0M"),
            "usage counters render compactly"
        );
        assert!(body.contains("离线"), "offline share-b is labelled");
        assert!(body.contains("共享"), "shared access badge renders");
        assert!(
            body.contains("长期"),
            "far-future expiry renders as long-lived"
        );

        // A later sync uses the rotating refresh session and does not need the password.
        let edit_form = format!(
            "name=&slug=&sort_order=0&allow_inference=on&router_url={router_url}&admin_email=admin%40example.com&sync_import=1"
        );
        let response = post_form(
            &h.router,
            "/admin/environments/1",
            &edit_form,
            Some(&cookie),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "refresh sync report renders"
        );
        let rotated: String = h
            .state
            .db
            .with(|conn| {
                Ok(crate::store::get_setting(conn, "router_refresh_token.1")?.unwrap_or_default())
            })
            .expect("rotated refresh token");
        assert_eq!(rotated, "refresh-rotated");

        let response = post_form(&h.router, "/admin/environments/1/sync", "", Some(&cookie)).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "manual router sync report renders"
        );
        let body = body_string(response).await;
        assert!(
            body.contains("Router 导入结果"),
            "manual sync report: {}",
            body.chars().take(300).collect::<String>()
        );
        let (rotated, sync_status, sync_detail) = h
            .state
            .db
            .with(|conn| {
                Ok((
                    crate::store::get_setting(conn, "router_refresh_token.1")?.unwrap_or_default(),
                    crate::store::get_setting(conn, "router_last_sync_status.1")?
                        .unwrap_or_default(),
                    crate::store::get_setting(conn, "router_last_sync_detail.1")?
                        .unwrap_or_default(),
                ))
            })
            .expect("manual sync state");
        assert_eq!(rotated, "refresh-rotated-2");
        assert_eq!(sync_status, "ok");
        assert!(
            sync_detail.contains("读取 share"),
            "sync detail recorded: {sync_detail}"
        );

        let response =
            post_form(&h.router, "/admin/environments/1/delete", "", Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let leftover_router_keys: i64 = h
            .state
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM settings WHERE key LIKE 'router_device_secret.1'
                        OR key LIKE 'router_device_id.1'
                        OR key LIKE 'router_refresh_token.1'
                        OR key LIKE 'router_last_sync_at.1'
                        OR key LIKE 'router_last_sync_status.1'
                        OR key LIKE 'router_last_sync_detail.1'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .expect("router cleanup count");
        assert_eq!(
            leftover_router_keys, 0,
            "environment delete removes every scoped Router setting"
        );
        server.abort();
    }

    fn test_share_card(share_id: &str, present: bool) -> crate::models::ShareCard {
        crate::models::ShareCard {
            id: 0,
            environment_id: 1,
            share_id: share_id.to_string(),
            provider_type: "codex_oauth".to_string(),
            share_name: format!("Card {share_id}"),
            description: String::new(),
            provider_name: "OpenAI".to_string(),
            base_url: format!("https://{share_id}.example.com"),
            app_type: "codex".to_string(),
            protocols: vec![
                crate::models::Protocol::Responses,
                crate::models::Protocol::Chat,
            ],
            model_messages: String::new(),
            model_responses: "alias-model".to_string(),
            model_chat: "alias-model".to_string(),
            model_generate_content: String::new(),
            icon: "openai".to_string(),
            icon_color: String::new(),
            family_id: "family.openai_oauth".to_string(),
            access: "owner".to_string(),
            is_online: true,
            can_invoke: true,
            share_status: "active".to_string(),
            tokens_used: 100,
            token_limit: -1,
            parallel_limit: 2,
            active_requests: 0,
            requests_count: 1,
            expires_at: "2999-01-01T00:00:00Z".to_string(),
            present,
            first_seen_at: 0,
            last_seen_at: 0,
        }
    }

    #[tokio::test]
    async fn share_card_select_endpoint_writes_and_switches_targets() {
        let h = authed_harness();
        let cookie = fully_authenticated_cookie(&h).await;
        let now = util::now_millis();
        let (present_id, ghost_id, second_id) = h
            .state
            .db
            .with(|conn| {
                let present = test_share_card("share-live", true);
                let ghost = test_share_card("share-ghost", false);
                let second = test_share_card("share-other", true);
                let (present_id, _) = crate::store::upsert_share_card(conn, &present, now)?;
                let (ghost_id, _) = crate::store::upsert_share_card(conn, &ghost, now)?;
                let (second_id, _) = crate::store::upsert_share_card(conn, &second, now)?;
                Ok((present_id, ghost_id, second_id))
            })
            .expect("insert share cards");

        let response = post_form(
            &h.router,
            &format!("/admin/share-cards/{present_id}/select"),
            "",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            location.contains("/admin/providers?provider=codex-oauth"),
            "redirects to the provider tab: {location}"
        );

        let response = post_form(
            &h.router,
            &format!("/admin/share-cards/{ghost_id}/select"),
            "",
            Some(&cookie),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "ghosted cards cannot be selected"
        );
        let body = body_string(response).await;
        assert!(body.contains("不能选择"), "ghost rejection explains itself");

        // Operator tuning survives a reselect; the share projection switches.
        h.state
            .db
            .with(|conn| {
                let provider = crate::store::list_providers(conn)?
                    .into_iter()
                    .find(|p| p.provider_type == "codex_oauth")
                    .expect("codex provider");
                let mut target = crate::store::get_target_by_pair(conn, provider.id, 1)?
                    .expect("target after select");
                target.min_interval_secs = 99;
                crate::store::update_target(conn, &target, crate::models::KeyUpdate::Keep, now)?;
                Ok(())
            })
            .expect("tune target");

        let response = post_form(
            &h.router,
            &format!("/admin/share-cards/{second_id}/select"),
            "",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let (share_id, interval) = h
            .state
            .db
            .with(|conn| {
                let provider = crate::store::list_providers(conn)?
                    .into_iter()
                    .find(|p| p.provider_type == "codex_oauth")
                    .expect("codex provider");
                let target = crate::store::get_target_by_pair(conn, provider.id, 1)?
                    .expect("target after reselect");
                Ok((target.share_id.clone(), target.min_interval_secs))
            })
            .expect("reselect assertions");
        assert_eq!(
            share_id, "share-other",
            "reselect switches the share projection"
        );
        assert_eq!(interval, 99, "operator tuning survives the switch");

        // Exactly one target exists for the pair across all three selections.
        let target_rows: i64 = h
            .state
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM targets WHERE environment_id = 1",
                    [],
                    |r| r.get(0),
                )?)
            })
            .expect("target count");
        assert_eq!(
            target_rows, 1,
            "selection upserts one target per provider x environment"
        );
    }

    /// Native-pair automation semantics on the matrix: native cells render
    /// enrolled by default and their toggle flips the effective state;
    /// non-native cells render a disabled marker and reject the toggle.
    #[tokio::test]
    async fn cell_auto_toggle_follows_native_pair_semantics() {
        let h = authed_harness();
        let cookie = fully_authenticated_cookie(&h).await;
        // Seeded agents start disabled (machine scan enables them); the
        // matrix only renders enabled rows.
        h.state
            .db
            .with(|conn| {
                conn.execute("UPDATE agents SET enabled = 1", [])?;
                Ok(())
            })
            .expect("enable agents");

        // The matrix renders 自动开 for a native pairing (codex × codex-oauth)
        // without any controls row, and 非原生 for a cross-product one.
        let body = body_string(get(&h.router, "/admin/matrix", Some(&cookie)).await).await;
        assert!(body.contains("自动开"), "native cells default to enrolled");
        assert!(
            body.contains("非原生"),
            "non-native cells show the disabled marker"
        );

        // Toggling a native cell once opts it out…
        let response = post_form(
            &h.router,
            "/admin/cells/test/codex/codex-oauth/auto",
            "",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let state: Option<bool> = h
            .state
            .db
            .with(|conn| {
                let agent = crate::store::list_agents(conn)?
                    .into_iter()
                    .find(|a| a.key == "codex")
                    .expect("codex agent");
                let provider = crate::store::list_providers(conn)?
                    .into_iter()
                    .find(|p| p.key == "codex-oauth")
                    .expect("codex provider");
                Ok(crate::store::cell_auto_states(conn, 1)?
                    .get(&(agent.id, provider.id))
                    .copied())
            })
            .expect("state query");
        assert_eq!(
            state,
            Some(false),
            "first toggle writes the explicit opt-out"
        );

        // …and the matrix then renders 自动关 for that pairing.
        let body = body_string(get(&h.router, "/admin/matrix", Some(&cookie)).await).await;
        assert!(
            body.contains("自动关"),
            "opted-out native cells render as off"
        );

        // Toggling again re-enrolls.
        let response = post_form(
            &h.router,
            "/admin/cells/test/codex/codex-oauth/auto",
            "",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let state: Option<bool> = h
            .state
            .db
            .with(|conn| {
                let agent = crate::store::list_agents(conn)?
                    .into_iter()
                    .find(|a| a.key == "codex")
                    .expect("codex agent");
                let provider = crate::store::list_providers(conn)?
                    .into_iter()
                    .find(|p| p.key == "codex-oauth")
                    .expect("codex provider");
                Ok(crate::store::cell_auto_states(conn, 1)?
                    .get(&(agent.id, provider.id))
                    .copied())
            })
            .expect("state query");
        assert_eq!(state, Some(true), "second toggle re-enrolls the cell");

        // A cross-product cell (grok × codex-oauth) can never be toggled.
        let response = post_form(
            &h.router,
            "/admin/cells/test/grok/codex-oauth/auto",
            "",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_string(response).await;
        assert!(
            body.contains("原生 CLI"),
            "rejection explains the native-only rule"
        );
    }

    #[test]
    fn error_page_renders() {
        let page = ErrorPage {
            asset_version: ASSET_VERSION,
            status: 404,
            heading: "没找到".to_string(),
            message: "测试".to_string(),
        };
        let html = page.render().expect("error page renders");
        assert!(html.contains("404"));
        assert!(html.contains("测试"));
    }
    #[tokio::test]
    async fn environment_trimmed_form_roundtrip_without_legacy_fields() {
        // The advanced sections (identity/inference, public matrix) were
        // removed from the form; real submissions no longer carry those
        // fields. The backend must still deserialize and default them.
        let h = authed_harness_no_env();
        let cookie = fully_authenticated_cookie(&h).await;

        // Slug validation still guards creation input.
        let invalid = post_form(
            &h.router,
            "/admin/environments/new",
            "name=x&slug=BAD_SLUG&sort_order=0",
            Some(&cookie),
        )
        .await;
        let body = body_string(invalid).await;
        assert!(
            body.contains("slug"),
            "invalid slug re-renders with an error"
        );

        let create = post_form(
            &h.router,
            "/admin/environments/new",
            "router_url=https%3A%2F%2Frouter.demo.example.com",
            Some(&cookie),
        )
        .await;
        assert_eq!(create.status(), StatusCode::SEE_OTHER, "create redirects");

        let (name, slug, public, allow_inference): (String, String, i64, i64) = h
            .state
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT name, slug, public, allow_inference FROM environments WHERE slug='demo'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .unwrap();
        assert_eq!(
            name, "router.demo.example.com",
            "name derives from the router host"
        );
        assert_eq!(slug, "demo");
        assert_eq!(public, 0, "new environments are private");
        assert_eq!(allow_inference, 0, "inference requires explicit opt in");

        let id: i64 = h
            .state
            .db
            .with(|conn| {
                Ok(
                    conn.query_row("SELECT id FROM environments WHERE slug='demo'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        let update = post_form(
            &h.router,
            &format!("/admin/environments/{id}"),
            "notes=trimmed+update",
            Some(&cookie),
        )
        .await;
        assert_eq!(update.status(), StatusCode::SEE_OTHER, "update redirects");
        let (name_after, notes): (String, String) = h
            .state
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT name, notes FROM environments WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(
            name_after, "router.demo.example.com",
            "update preserves the stored name"
        );
        assert_eq!(notes, "trimmed update");
    }
}
