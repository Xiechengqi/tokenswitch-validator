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
use askama::Template;
use crate::auth;
use crate::{util, AppState};

/// Crate version stamped onto asset URLs so deploys bust caches.
pub const ASSET_VERSION: &str = env!("CARGO_PKG_VERSION");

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
    auth_pages::bootstrap_initial_password(&state);
    let web = WebState { app: state };

    // Authenticated admin area. `route_layer` is scoped to exactly these
    // routes; everything merged in later stays public.
    let admin = Router::new()
        .route("/admin", get(pages::dashboard))
        .route("/admin/matrix", get(pages::matrix))
        .route(
            "/admin/cells/{env}/{agent}/{provider}",
            get(pages::cell_drawer),
        )
        .route(
            "/admin/cells/{env}/{agent}/{provider}/run",
            post(pages::cell_run),
        )
        .route("/admin/runs", get(pages::runs))
        .route("/admin/runs/{id}", get(pages::run_detail))
        .route("/admin/audits", get(pages::audits))
        .route("/admin/events", get(sse_events))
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
    if request.method() == Method::POST && !origin_check_passed(request.headers()) {
        let body = origin_rejection_body(request.headers());
        tracing::warn!(body = %body.trim(), "POST rejected by origin check");
        return (StatusCode::FORBIDDEN, body).into_response();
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

/// CSRF origin check for POSTs. The invariant is Origin authority == Host
/// authority: the browser only attaches the host-scoped session cookie when
/// the request targets this service, and on a genuine same-site form POST it
/// derives both headers from the same URL. A cross-site attacker's Origin can
/// never match our Host. Comparing against the configured public base URL
/// instead would break legitimate access for a self-hosted service that is
/// naturally reachable through several names at once (LAN IP, tailscale IP,
/// hostname, reverse-proxy domain) without buying any security. A missing
/// Origin header passes: browsers always send it on cross-site form POSTs,
/// and the SameSite=Strict session cookie never leaves the origin anyway, so
/// a headerless POST can only come from a non-browser client.
pub(crate) fn origin_check_passed(headers: &HeaderMap) -> bool {
    origin_verdict(headers).passed()
}

#[derive(Debug)]
pub(crate) enum OriginVerdict {
    NoOriginHeader,
    NullOrigin,
    Matched,
    Mismatch { origin: String, host: String },
    NoHost,
    BadOriginEncoding,
}

impl OriginVerdict {
    pub(crate) fn passed(&self) -> bool {
        match self {
            // A missing Origin can only come from a non-browser client.
            OriginVerdict::NoOriginHeader => true,
            // Sandboxed frames and some privacy-preserving or proxying setups
            // serialize the origin as `null`. SameSite=Strict is the primary
            // CSRF control and already covers cookie-bearing browsers here.
            OriginVerdict::NullOrigin => true,
            OriginVerdict::Matched => true,
            _ => false,
        }
    }
}

pub(crate) fn origin_verdict(headers: &HeaderMap) -> OriginVerdict {
    let origin = match headers.get(header::ORIGIN) {
        None => return OriginVerdict::NoOriginHeader,
        Some(v) => match v.to_str() {
            Ok(o) => o,
            Err(_) => return OriginVerdict::BadOriginEncoding,
        },
    };
    if origin == "null" {
        return OriginVerdict::NullOrigin;
    }
    match headers.get(header::HOST).and_then(|h| h.to_str().ok()) {
        Some(host) => {
            if origin_matches_host(origin, host) {
                OriginVerdict::Matched
            } else {
                OriginVerdict::Mismatch {
                    origin: origin.to_string(),
                    host: host.to_string(),
                }
            }
        }
        None => OriginVerdict::NoHost,
    }
}

/// 403 body for a failed origin check. Origin and Host are not secrets; echoing
/// them makes access-path header rewrites (proxies, tunnels, panels) visible
/// to the operator instead of undiagnosable.
pub(crate) fn origin_rejection_body(headers: &HeaderMap) -> String {
    match origin_verdict(headers) {
        OriginVerdict::Mismatch { origin, host } => format!(
            "origin not allowed\n\nserver received:\n  Origin: {origin}\n  Host:   {host}\n\n这两个值在合法同站请求中必须一致。如果你的访问链路经过代理/隧道/内网穿透面板改写了其中任何一个，请改用直连路径访问，或在反向代理中正确透传 Host 头。\n"
        ),
        OriginVerdict::NoHost => "origin not allowed (missing Host header)\n".to_string(),
        OriginVerdict::BadOriginEncoding => "origin not allowed (invalid Origin header)\n".to_string(),
        other => format!("origin not allowed ({other:?})\n"),
    }
}

/// Compare the authority of an Origin header value with a Host header value.
/// Both are browser-derived from the same URL, so a case-insensitive exact
/// authority match is the correct strictness.
fn origin_matches_host(origin: &str, host: &str) -> bool {
    let parsed = url::Url::parse(origin);
    match parsed {
        Ok(u) => {
            let authority = match u.port() {
                Some(port) => format!("{}:{}", u.host_str().unwrap_or(""), port),
                None => u.host_str().unwrap_or("").to_string(),
            };
            !authority.is_empty() && authority.eq_ignore_ascii_case(host.trim())
        }
        Err(_) => false,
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

// ---------------------------------------------------------------------------
// Render + flow smoke tests: memory database, seeded presets, full auth flow
// ---------------------------------------------------------------------------


/// SSE stream of run lifecycle events for live admin UI updates.
pub(crate) async fn sse_events(
    State(state): State<WebState>,
) -> impl axum::response::IntoResponse {
    use axum::response::sse::{Event, Sse};
    use futures_util::stream::StreamExt;
    let rx = state.app.events.subscribe();
    let stream = tokio_stream::wrappers::BroadcastStream::new(rx)
        .filter_map(|msg| async move { msg.ok() })
        .map(|payload| Ok::<Event, std::convert::Infallible>(Event::default().data(payload)));
    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(std::time::Duration::from_secs(25))
            .text("ping"),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn origin_host_fallback_unconfigured() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, "http://100.117.184.61:8790".parse().unwrap());
        headers.insert(header::HOST, "100.117.184.61:8790".parse().unwrap());
        assert!(origin_check_passed(&headers));

        // Cross-origin attack: Origin does not match Host.
        headers.insert(header::ORIGIN, "http://evil.example".parse().unwrap());
        assert!(!origin_check_passed(&headers));

        // Missing Host with empty config fails closed when Origin present.
        let mut bare = HeaderMap::new();
        bare.insert(header::ORIGIN, "http://100.117.184.61:8790".parse().unwrap());
        assert!(!origin_check_passed(&bare));

        // Missing Origin still passes (non-browser client).
        let empty = HeaderMap::new();
        assert!(origin_check_passed(&empty));
    }

    #[test]
    fn origin_null_and_diagnostics() {
        // null origin passes (sandboxed frames, privacy browsers); SameSite=Strict is primary.
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, "null".parse().unwrap());
        headers.insert(header::HOST, "example.com:8790".parse().unwrap());
        assert!(origin_check_passed(&headers));

        // mismatch verdict carries both values for diagnosis.
        headers.insert(header::ORIGIN, "http://localhost:8790".parse().unwrap());
        headers.insert(header::HOST, "127.0.0.1:8790".parse().unwrap());
        assert!(!origin_check_passed(&headers));
        match origin_verdict(&headers) {
            OriginVerdict::Mismatch { origin, host } => {
                assert_eq!(origin, "http://localhost:8790");
                assert_eq!(host, "127.0.0.1:8790");
            }
            other => panic!("expected mismatch, got {other:?}"),
        }
        let body = origin_rejection_body(&headers);
        assert!(body.contains("http://localhost:8790"));
        assert!(body.contains("127.0.0.1:8790"));
    }

    #[test]
    fn origin_host_fallback_case_and_port() {
        assert!(origin_matches_host("http://EXAMPLE.com:8790", "example.com:8790"));
        assert!(!origin_matches_host("http://example.com:8790", "example.com:9999"));
        assert!(!origin_matches_host("not a url", "example.com"));
    }

    use super::*;
    use crate::db::Db;
    use crate::{seed, Config};
    use axum::body::Body;
    use axum::http::Request;
    use std::path::PathBuf;
    use tower::ServiceExt;

    struct Harness {
        router: Router,
        state: Arc<AppState>,
        _dir: tempfile::TempDir,
    }

    fn harness() -> Harness {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open_memory().expect("memory db");
        let now = util::now_millis();
        db.with(|conn| {
            seed::seed_if_empty(conn, now)?;
            crate::store::insert_environment(
                conn,
                &crate::models::Environment {
                    id: 0,
                    slug: "test".to_string(),
                    name: "测试环境".to_string(),
                    router_url: "https://router.example.com".to_string(),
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
        let config = Config {
            listen: "127.0.0.1:0".to_string(),
            data_dir: dir.path().to_path_buf(),
            public_base_url: String::new(),
            trusted_proxies: String::new(),
            client_ip_header: String::new(),
        };
        let orch_dir = tempfile::tempdir().expect("orch tempdir");
        let orch_db = crate::db::Db::open(&orch_dir.path().join("orch.db")).expect("orch db");
        let orchestrator = std::sync::Arc::new(crate::runner::orchestrator::Orchestrator::new(
            std::sync::Arc::new(orch_db),
            orch_dir.path().to_path_buf(),
            crate::runner::orchestrator::OrchestratorConfig::default(),
        ));
        std::mem::forget(orch_dir);
        let state = AppState::new(db, config, orchestrator, tokio::sync::broadcast::channel(16).0);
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

    fn get(router: &Router, path: &str, cookie: Option<&str>) -> impl std::future::Future<Output = Response> {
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

    fn cookie_from(response: &Response) -> String {
        let raw = response
            .headers()
            .get("set-cookie")
            .expect("set-cookie header")
            .to_str()
            .expect("utf8 cookie");
        raw.split(';').next().expect("cookie pair").to_string()
    }

    fn initial_password(dir: &PathBuf) -> String {
        std::fs::read_to_string(dir.join(auth::INITIAL_PASSWORD_FILE))
            .expect("initial password file")
            .trim()
            .to_string()
    }

    /// Drive the entire first-run story through the real middleware and
    /// handlers: redirect → login → forced password change → forced TOTP
    /// binding → dashboard, then spot-check every other page renders.
    #[tokio::test]
    async fn full_first_run_flow_and_page_smoke() {
        let h = harness();
        let data_dir = h.state.config.data_dir.clone();

        // 1. Unauthenticated /admin redirects to /login.
        let response = get(&h.router, "/admin", None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/login")
        );

        // 2. The login page renders.
        let response = get(&h.router, "/login", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("password"), "login form renders: {}", &body[..200.min(body.len())]);

        // 3. Wrong password is a generic 401.
        let response = post_form(&h.router, "/login", "password=wrong-password", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // 4. Correct initial password sets the cookie and forces the change.
        let password = initial_password(&data_dir);
        let form = format!("password={}", urlencoding(&password));
        let response = post_form(&h.router, "/login", &form, None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "login redirects");
        let cookie = cookie_from(&response);
        assert!(cookie.starts_with(auth::SESSION_COOKIE_NAME));
        let location = response.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert_eq!(location, "/admin/password");

        // 5. The session is confined to the forced flow until finished.
        let response = get(&h.router, "/admin", Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/admin/password")
        );

        // 6. Change the password; next stop is TOTP binding.
        let response = post_form(
            &h.router,
            "/admin/password",
            "new_password=correct-horse-battery&confirm_password=correct-horse-battery",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "password change redirects");
        assert_eq!(
            response.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/admin/totp")
        );

        // 7. TOTP page renders a QR code svg.
        let response = get(&h.router, "/admin/totp", Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("<svg"), "qr svg renders");

        // 8. Verify with the real current TOTP code.
        let secret = h
            .state
            .db
            .with(|conn| crate::store::get_setting(conn, "admin_totp_secret_pending"))
            .expect("setting")
            .expect("pending secret");
        let now_secs = util::now_millis() / 1000;
        let code = auth::totp_now(&secret, now_secs as u64);
        let response = post_form(&h.router, "/admin/totp", &format!("code={}", code), Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "totp verify redirects: {}", response.status());
        assert_eq!(
            response.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/admin")
        );

        // 9. Fully authenticated: every page renders. Assert status and that
        // the HTML shell actually made it out.
        let pages = [
            "/admin",
            "/admin/matrix",
            "/admin/runs",
            "/admin/audits",
            "/admin/agents",
            "/admin/agents/new",
            "/admin/providers",
            "/admin/providers/new",
            "/admin/targets",
            "/admin/targets/new",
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

        // 10. Edit pages render for the seeded rows.
        let (agent_id, provider_id) = h
            .state
            .db
            .with(|conn| {
                let agent = crate::store::list_agents(conn)?.into_iter().next().expect("seeded agent");
                let provider = crate::store::list_providers(conn)?.into_iter().next().expect("seeded provider");
                Ok((agent.id, provider.id))
            })
            .expect("ids");
        for path in [
            format!("/admin/agents/{}", agent_id),
            format!("/admin/providers/{}", provider_id),
            "/admin/environments/1".to_string(),
        ] {
            let response = get(&h.router, &path, Some(&cookie)).await;
            assert_eq!(response.status(), StatusCode::OK, "{} renders", path);
        }

        // 11. The cell drawer fragment and run detail render too.
        let (agent_key, provider_key) = h
            .state
            .db
            .with(|conn| {
                let agent = crate::store::list_agents(conn)?.into_iter().next().expect("seeded agent");
                let provider = crate::store::list_providers(conn)?.into_iter().next().expect("seeded provider");
                Ok((agent.key, provider.key))
            })
            .expect("keys");
        let drawer_path = format!("/admin/cells/test/{}/{}", agent_key, provider_key);
        let response = get(&h.router, &drawer_path, Some(&cookie)).await;
        let status = response.status();
        let body = body_string(response).await;
        assert_eq!(status, StatusCode::OK, "cell drawer renders: {}", &body[..200.min(body.len())]);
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
        assert_eq!(status, StatusCode::OK, "run detail renders: {}", &body[..200.min(body.len())]);

        // 12. Static assets serve with the right content type.
        let response = get(&h.router, "/assets/style.css", None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let ct = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(ct.starts_with("text/css"), "css content type: {}", ct);
        let response = get(&h.router, "/assets/htmx.min.js", None).await;
        assert_eq!(response.status(), StatusCode::OK, "htmx asset serves");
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
        let h = harness();
        let data_dir = h.state.config.data_dir.clone();
        let password = initial_password(&data_dir);
        let form = format!("password={}", urlencoding(&password));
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
            response.headers().get("location").and_then(|v| v.to_str().ok()),
            Some("/login")
        );
    }

    /// Login plus the two forced flows, returning a cookie that reaches the
    /// whole admin panel.
    async fn fully_authenticated_cookie(h: &Harness) -> String {
        let password = initial_password(&h.state.config.data_dir);
        let form = format!("password={}", urlencoding(&password));
        let response = post_form(&h.router, "/login", &form, None).await;
        let cookie = cookie_from(&response);
        post_form(
            &h.router,
            "/admin/password",
            "new_password=correct-horse-battery&confirm_password=correct-horse-battery",
            Some(&cookie),
        )
        .await;
        // The pending secret is minted lazily on the first render of the
        // binding page, so visit it before reading the setting back.
        get(&h.router, "/admin/totp", Some(&cookie)).await;
        let secret = h
            .state
            .db
            .with(|conn| crate::store::get_setting(conn, "admin_totp_secret_pending"))
            .expect("setting")
            .expect("pending secret");
        let now_secs = util::now_millis() / 1000;
        let code = auth::totp_now(&secret, now_secs as u64);
        post_form(&h.router, "/admin/totp", &format!("code={}", code), Some(&cookie)).await;
        cookie
    }

    #[tokio::test]
    async fn crud_roundtrip_smoke() {
        let h = harness();
        let cookie = fully_authenticated_cookie(&h).await;

        // Environment creation validates slugs and lands back on the edit page.
        let response = post_form(
            &h.router,
            "/admin/environments/new",
            "name=x&slug=BAD_SLUG&sort_order=0",
            Some(&cookie),
        )
        .await;
        let body = body_string(response).await;
        assert!(body.contains("slug"), "invalid slug re-renders with an error");

        let response = post_form(
            &h.router,
            "/admin/environments/new",
            "name=生产&slug=prod&sort_order=1&allow_inference=on&router_url=https%3A%2F%2Fr.example.com",
            Some(&cookie),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "environment created");

        // Settings round-trip: post the whole form, then the values stick.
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
        let stored: String = h
            .state
            .db
            .with(|conn| Ok(crate::store::get_setting(conn, "concurrency")?.unwrap_or_default()))
            .expect("read back");
        assert_eq!(stored, "2");

        // Audit rows exist for everything the flow did.
        let audits: i64 = h
            .state
            .db
            .with(|conn| {
                let n: i64 = conn.query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0))?;
                Ok(n)
            })
            .expect("audit count");
        assert!(audits >= 2, "login + settings writes audited, got {}", audits);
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
}
