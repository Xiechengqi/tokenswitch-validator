//! Admin web layer (PLAN §9, S1.7–S1.14): server-rendered pages with askama,
//! cookie-session authentication, Origin CSRF checks and embedded static
//! assets.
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

use std::net::IpAddr;
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, FromRequestParts, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use tokio::sync::RwLock;

use crate::auth::{self, LoginThrottle};
use crate::{util, AppState};

/// Crate version stamped onto asset URLs so deploys bust caches.
pub const ASSET_VERSION: &str = env!("CARGO_PKG_VERSION");

/// State for the whole web subtree. Wraps the shared [`AppState`] and adds
/// web-only state (login throttle) that does not belong in `main.rs`.
#[derive(Clone)]
pub struct WebState {
    pub app: Arc<AppState>,
    pub throttle: Arc<RwLock<LoginThrottle>>,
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
    auth_pages::bootstrap_initial_password(&state);
    let web = WebState {
        app: state,
        throttle: Arc::new(RwLock::new(LoginThrottle::new())),
    };

    // Authenticated admin area. `route_layer` is scoped to exactly these
    // routes; everything merged in later stays public.
    let admin = Router::new()
        .route("/admin", get(pages::dashboard))
        .route("/admin/matrix", get(pages::matrix))
        .route(
            "/admin/cells/{env}/{agent}/{provider}",
            get(pages::cell_drawer),
        )
        .route("/admin/runs", get(pages::runs))
        .route("/admin/runs/{id}", get(pages::run_detail))
        .route("/admin/audits", get(pages::audits))
        .route("/admin/password", get(auth_pages::password_page).post(auth_pages::password_post))
        .route("/admin/totp", get(auth_pages::totp_page).post(auth_pages::totp_post))
        .route("/admin/settings", get(crud::settings_page).post(crud::settings_post))
        .route("/admin/environments", get(crud::environments_list))
        .route(
            "/admin/environments/new",
            get(crud::environment_new).post(crud::environment_create),
        )
        .route(
            "/admin/environments/{id}",
            get(crud::environment_edit).post(crud::environment_update),
        )
        .route("/admin/environments/{id}/delete", post(crud::environment_delete))
        .route("/admin/agents", get(crud::agents_list))
        .route("/admin/agents/new", get(crud::agent_new).post(crud::agent_create))
        .route("/admin/agents/{id}", get(crud::agent_edit).post(crud::agent_update))
        .route("/admin/agents/{id}/delete", post(crud::agent_delete))
        .route("/admin/agents/{id}/toggle-enabled", post(crud::agent_toggle_enabled))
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
        .route("/admin/targets", get(crud::targets_list))
        .route("/admin/targets/new", get(crud::target_new).post(crud::target_create))
        .route("/admin/targets/{id}", get(crud::target_edit).post(crud::target_update))
        .route("/admin/targets/{id}/delete", post(crud::target_delete))
        .route_layer(middleware::from_fn_with_state(web.clone(), admin_auth_mw));

    let public = Router::new()
        .route("/login", get(auth_pages::login_page).post(auth_pages::login_post))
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
/// - POSTs with an `Origin` header must match the public base URL (CSRF);
/// - the session cookie must map to a live in-memory session;
/// - sessions flagged `must_change_password` / `totp_pending` are confined to
///   the respective forced-flow pages;
/// - htmx requests get `HX-Redirect` instead of a plain 303 so the client
///   performs a full navigation.
async fn admin_auth_mw(
    State(state): State<WebState>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.method() == Method::POST && !origin_check_passed(request.headers(), &state.app.config.public_base_url) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }

    let htmx = request.headers().contains_key("hx-request");
    let token = cookie_value(request.headers(), auth::SESSION_COOKIE_NAME).map(str::to_owned);
    let now_secs = util::now_millis() / 1000;

    let snapshot = {
        let sessions = state.app.sessions.read().await;
        token.as_deref().and_then(|t| {
            sessions.get(t).map(|s| {
                (
                    t.to_string(),
                    s.created_at,
                    s.must_change_password,
                    s.totp_pending,
                )
            })
        })
    };

    let Some((token, created_at, must_change_password, totp_pending)) = snapshot else {
        return login_redirect(htmx);
    };

    if auth::session_expired(created_at, now_secs) {
        state.app.sessions.write().await.remove(&token);
        return login_redirect(htmx);
    }

    let path = request.uri().path().to_string();
    if must_change_password && !path.starts_with("/admin/password") {
        return redirect_or_hx(htmx, "/admin/password");
    }
    if !must_change_password && totp_pending && !path.starts_with("/admin/totp") {
        return redirect_or_hx(htmx, "/admin/totp");
    }

    request.extensions_mut().insert(SessionToken(token));
    next.run(request).await
}

/// PLAN §12 admin response headers. `unsafe-inline` is granted to styles only:
/// htmx is configured with `allowEval: false` and no inline scripts exist, so
/// script execution stays limited to same-origin files.
async fn security_headers_mw(State(_state): State<WebState>, request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; \
         font-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; \
         base-uri 'none'; form-action 'self'"
            .parse()
            .expect("static CSP header is valid"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        "nosniff".parse().expect("static header is valid"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        "no-referrer".parse().expect("static header is valid"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        "DENY".parse().expect("static header is valid"),
    );
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        "max-age=31536000; includeSubDomains"
            .parse()
            .expect("static header is valid"),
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

/// CSRF origin check for POSTs, per PLAN §12. A missing Origin header passes:
/// browsers always send it on cross-site form POSTs, and the SameSite=Strict
/// session cookie never leaves the origin anyway, so a headerless POST can
/// only come from a non-browser client. A present-but-mismatched Origin fails
/// closed. When no public base URL is configured the check is skipped.
pub(crate) fn origin_check_passed(headers: &HeaderMap, public_base_url: &str) -> bool {
    if public_base_url.trim().is_empty() {
        return true;
    }
    match headers.get(header::ORIGIN) {
        None => true,
        Some(v) => match v.to_str() {
            Ok(origin) => auth::origin_allowed(origin, public_base_url),
            Err(_) => false,
        },
    }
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

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let (status, heading, detail, log) = match self {
            WebError::NotFound(m) => (StatusCode::NOT_FOUND, "没找到 / Not found".to_string(), m, None),
            WebError::BadRequest(m) => {
                (StatusCode::BAD_REQUEST, "请求有误 / Bad request".to_string(), m, None)
            }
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
