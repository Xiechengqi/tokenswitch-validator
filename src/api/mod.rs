//! Public, unauthenticated API surface.
//!
//! The integration contract is intentionally the same shape as `web::router`:
//! this function builds its own small state wrapper, calls `.with_state`
//! internally and returns a `Router<()>` that `main.rs` can merge without the
//! integration layer knowing about rate-limiter state.

mod data;
mod rate_limit;

use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use askama::Template;
use axum::{
    extract::{ConnectInfo, Query, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

use crate::{embed, store, util, AppState};
use data::{embed_input, load_public_matrix_bundle, snapshot};
use rate_limit::{PublicRateLimiter, PUBLIC_RATE_LIMIT_PER_MINUTE};

const DEFAULT_ENV_SLUG: &str = "default";
const SVG_CACHE_CONTROL: &str = "public, max-age=60";
const JSON_CACHE_CONTROL: &str = "no-cache";
const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'";
const HTML_CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'unsafe-inline'; \
     frame-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// State for the public subtree. The limiter is deliberately outside
/// `AppState`: adding it here keeps this module integration-only and avoids
/// any change to `main.rs` or unrelated domain modules.
#[derive(Clone)]
struct ApiState {
    app: Arc<AppState>,
    rate_limiter: Arc<Mutex<PublicRateLimiter>>,
}

/// Build the public router. Merge the returned value into the application
/// router exactly like `web::router(state)`.
pub fn router(state: Arc<AppState>) -> Router {
    let api = ApiState {
        app: state,
        rate_limiter: Arc::new(Mutex::new(PublicRateLimiter::new(
            PUBLIC_RATE_LIMIT_PER_MINUTE,
        ))),
    };

    Router::new()
        .route("/", get(public_index))
        .route("/api/v1/matrix", get(public_matrix_json))
        .route("/api/v1/status", get(public_status))
        .route("/embed/matrix.svg", get(public_matrix_svg))
        .route_layer(middleware::from_fn_with_state(
            api.clone(),
            public_rate_limit_mw,
        ))
        .with_state(api)
}

// ---------------------------------------------------------------------------
// Rate limiting
// ---------------------------------------------------------------------------

async fn public_rate_limit_mw(
    State(state): State<ApiState>,
    request: Request,
    next: Next,
) -> Response {
    let ip = request_ip(&request, &state.app);
    let decision = {
        let mut limiter = state
            .rate_limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        limiter.check_and_record(ip, util::now_millis())
    };
    if decision.allowed {
        return next.run(request).await;
    }

    let mut response = (StatusCode::TOO_MANY_REQUESTS, "too many requests").into_response();
    if let Ok(value) = HeaderValue::from_str(&decision.retry_after_secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Resolve the client IP using the same trusted-proxy rules as the admin web
/// layer. In tests and other in-process uses without `ConnectInfo`, all
/// requests share the unspecified address, which is fail-closed for limiting.
fn request_ip(request: &Request, app: &AppState) -> IpAddr {
    let peer = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|connect_info| connect_info.0.ip());
    let mut ip = peer.unwrap_or(IpAddr::from([0, 0, 0, 0]));
    let Some(peer_ip) = peer else {
        return ip;
    };

    let trusted = app
        .config
        .trusted_nets()
        .iter()
        .any(|network| network.contains(&peer_ip));
    let header_name = app.config.client_ip_header.trim();
    if trusted && !header_name.is_empty() {
        if let Some(raw) = request
            .headers()
            .get(header_name)
            .and_then(|value| value.to_str().ok())
        {
            if let Some(first) = raw.split(',').next() {
                if let Ok(parsed) = first.trim().parse::<IpAddr>() {
                    ip = parsed;
                }
            }
        }
    }
    ip
}

// ---------------------------------------------------------------------------
// Public JSON matrix
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct EnvQuery {
    env: Option<String>,
}

async fn public_matrix_json(
    State(state): State<ApiState>,
    Query(query): Query<EnvQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let slug = requested_env_slug(query.env.as_deref());
    if !store::valid_slug(&slug) {
        return Err(ApiError::NotFound);
    }
    let Some(bundle) = load_public_matrix_bundle(&state.app, &slug).await? else {
        return Err(ApiError::NotFound);
    };

    let snapshot = snapshot(&bundle, util::now_millis());
    let public = snapshot.to_public(&bundle.environment, &bundle.settings);
    let etag = json_etag(&bundle.environment, &bundle.settings);
    if etag_matches(&headers, &etag) {
        return Ok(not_modified_response(&etag, JSON_CACHE_CONTROL));
    }

    let mut response = Json(public).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(JSON_CACHE_CONTROL),
    );
    insert_etag(&mut response, &etag);
    insert_public_cors_and_safety(&mut response);
    Ok(response)
}

fn json_etag(
    environment: &crate::models::Environment,
    settings: &crate::models::Settings,
) -> String {
    // Revision is the primary invalidator. The day and staleness threshold are
    // mixed in because stale flags can flip even when no write occurred;
    // public_show_models changes the JSON shape without a revision bump in the
    // current settings write path.
    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let stale_after = settings.stale_after_days.to_string();
    let show_models = settings.public_show_models.to_string();
    embed::etag_for(
        environment.revision.max(0) as u64,
        embed::Theme::Auto,
        &[
            "public-json",
            day.as_str(),
            stale_after.as_str(),
            show_models.as_str(),
        ],
    )
}

// ---------------------------------------------------------------------------
// Minimal public status
// ---------------------------------------------------------------------------

async fn public_status(State(state): State<ApiState>) -> Result<Response, ApiError> {
    let (environment_count, public_environment_count, db_last_run_finished_at) = state
        .app
        .db(|conn| {
            let environments = store::list_environments(conn)?;
            let public_count = environments
                .iter()
                .filter(|environment| environment.public)
                .count();
            let latest: Option<i64> =
                conn.query_row("SELECT MAX(finished_at) FROM runs", [], |row| row.get(0))?;
            Ok((environments.len() as i64, public_count as i64, latest))
        })
        .await?;

    let memory_last_run_finished_at = *state.app.last_run_finished_at.read().await;
    let last_run_finished_at = [memory_last_run_finished_at, db_last_run_finished_at]
        .into_iter()
        .flatten()
        .max();
    let active_runs = *state.app.active_runs.read().await;

    let mut response = Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "environment_count": environment_count,
        "public_environment_count": public_environment_count,
        "active_runs": active_runs,
        "last_run_finished_at": last_run_finished_at,
        "started_at": state.app.started_at,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    insert_public_cors_and_safety(&mut response);
    Ok(response)
}

// ---------------------------------------------------------------------------
// SVG embed
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct EmbedQuery {
    env: Option<String>,
    theme: Option<String>,
}

async fn public_matrix_svg(
    State(state): State<ApiState>,
    Query(query): Query<EmbedQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(theme) = parse_theme(query.theme.as_deref()) else {
        return not_found_svg_response();
    };
    let slug = requested_env_slug(query.env.as_deref());
    if !store::valid_slug(&slug) {
        return not_found_svg_response();
    }

    let bundle = match load_public_matrix_bundle(&state.app, &slug).await {
        Ok(Some(bundle)) => bundle,
        Ok(None) => return not_found_svg_response(),
        Err(error) => {
            tracing::error!(error = %error, "public matrix svg data load failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    let snapshot = snapshot(&bundle, util::now_millis());
    let input = embed_input(
        &snapshot,
        &bundle.environment,
        &bundle.settings,
        &state.app.config.public_base_url,
    );
    let etag = embed::etag_for_input(&input, theme);
    if etag_matches(&headers, &etag) {
        return not_modified_response(&etag, SVG_CACHE_CONTROL);
    }

    svg_response(
        StatusCode::OK,
        embed::render_matrix(&input, theme),
        Some(&etag),
    )
}

fn parse_theme(raw: Option<&str>) -> Option<embed::Theme> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Some(embed::Theme::Auto),
        Some("light") => Some(embed::Theme::Light),
        Some("dark") => Some(embed::Theme::Dark),
        Some("auto") => Some(embed::Theme::Auto),
        Some(_) => None,
    }
}

fn svg_response(status: StatusCode, body: String, etag: Option<&str>) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(SVG_CACHE_CONTROL),
    );
    if let Some(etag) = etag {
        insert_etag(&mut response, etag);
    }
    insert_public_cors_and_safety(&mut response);
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SVG_CSP),
    );
    response.headers_mut().insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("cross-origin"),
    );
    response
}

/// PLAN §10.2: unknown parameters, invalid parameters, missing environments
/// and unpublished environments all produce the same small 404 image. It has
/// no environment-derived content, so existence is not oracle-leaked.
fn not_found_svg_response() -> Response {
    svg_response(
        StatusCode::NOT_FOUND,
        concat!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"220\" height=\"52\" viewBox=\"0 0 220 52\" role=\"img\">",
            "<title>Matrix not found</title>",
            "<rect x=\"0.5\" y=\"0.5\" width=\"219\" height=\"51\" rx=\"8\" fill=\"#FFFFFF\" stroke=\"#CBD5E1\" stroke-dasharray=\"4 3\"/>",
            "<text x=\"110\" y=\"31\" text-anchor=\"middle\" font-size=\"12\" fill=\"#64748B\" font-family=\"Inter,ui-sans-serif,system-ui,-apple-system,'Segoe UI',sans-serif\">matrix not found</text>",
            "</svg>"
        )
        .to_string(),
        None,
    )
}

// ---------------------------------------------------------------------------
// Public landing page
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/public_index.html")]
struct PublicIndexTemplate {
    public_base_url: String,
    env_slug: String,
    matrix_src: String,
    matrix_light_src: String,
    matrix_dark_src: String,
    json_url: String,
    status_url: String,
    markdown_snippet: String,
    img_snippet: String,
    iframe_snippet: String,
    has_public_env: bool,
}

struct LandingData {
    env_slug: String,
    has_public_env: bool,
    public_base_url: String,
}

async fn public_index(State(state): State<ApiState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let data = state
        .app
        .db(|conn| {
            let settings = store::load_settings(conn)?;
            let environments = store::list_environments(conn)?;
            let public_environments: Vec<&crate::models::Environment> = environments
                .iter()
                .filter(|environment| environment.public)
                .collect();

            let configured = settings.default_public_env.trim();
            let selected = public_environments
                .iter()
                .copied()
                .find(|environment| !configured.is_empty() && environment.slug == configured)
                .or_else(|| {
                    public_environments
                        .iter()
                        .copied()
                        .find(|environment| environment.slug == DEFAULT_ENV_SLUG)
                })
                .or_else(|| public_environments.first().copied());

            let stored_public_base_url = store::get_setting(conn, "public_base_url")?
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            Ok::<_, anyhow::Error>((
                selected.map(|environment| environment.slug.clone()),
                stored_public_base_url,
            ))
        })
        .await?;

    let (selected_slug, settings_base_url) = data;
    let mut base_url =
        settings_base_url.unwrap_or_else(|| state.app.config.public_base_url.trim().to_string());
    if base_url.is_empty() {
        base_url = host_derived_base(&headers);
    }
    let landing = LandingData {
        env_slug: selected_slug
            .clone()
            .unwrap_or_else(|| DEFAULT_ENV_SLUG.to_string()),
        has_public_env: selected_slug.is_some(),
        public_base_url: base_url,
    };

    let template = landing_template(&landing);
    let html = template
        .render()
        .map_err(|error| ApiError::Internal(error.into()))?;
    let mut response = Html(html).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(HTML_CSP),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    Ok(response)
}

fn landing_template(data: &LandingData) -> PublicIndexTemplate {
    let slug = &data.env_slug;
    let matrix_path = format!("/embed/matrix.svg?env={slug}&theme=auto");
    let matrix_light_path = format!("/embed/matrix.svg?env={slug}&theme=light");
    let matrix_dark_path = format!("/embed/matrix.svg?env={slug}&theme=dark");
    let json_path = format!("/api/v1/matrix?env={slug}");
    let status_path = "/api/v1/status".to_string();

    let matrix_url = absolute_or_relative(&data.public_base_url, &matrix_path);
    let matrix_light_url = absolute_or_relative(&data.public_base_url, &matrix_light_path);
    let matrix_dark_url = absolute_or_relative(&data.public_base_url, &matrix_dark_path);
    let json_url = absolute_or_relative(&data.public_base_url, &json_path);
    let status_url = absolute_or_relative(&data.public_base_url, &status_path);
    let landing_url = absolute_or_relative(&data.public_base_url, "/");

    let markdown_snippet =
        format!("[![TokenSwitch compatibility matrix]({matrix_url})]({landing_url})");
    let img_snippet = format!(
        "<a href=\"{landing_url}\">\n  <img src=\"{matrix_url}\" alt=\"TokenSwitch compatibility matrix\">\n</a>"
    );
    let iframe_snippet = format!(
        "<iframe src=\"{matrix_url}\" width=\"960\" height=\"440\" loading=\"lazy\" title=\"TokenSwitch compatibility matrix\" style=\"border:0\"></iframe>"
    );

    PublicIndexTemplate {
        public_base_url: if data.public_base_url.trim().is_empty() {
            "(relative URLs)".to_string()
        } else {
            data.public_base_url.clone()
        },
        env_slug: slug.clone(),
        matrix_src: matrix_url,
        matrix_light_src: matrix_light_url,
        matrix_dark_src: matrix_dark_url,
        json_url,
        status_url,
        markdown_snippet,
        img_snippet,
        iframe_snippet,
        has_public_env: data.has_public_env,
    }
}

/// Derive an absolute base URL from the request when nothing is configured:
/// the visitor reached the landing page through this very host, so snippets
/// copied from it are correct for the same audience. `x-forwarded-proto`
/// carries the public scheme through a TLS-terminating proxy.
fn host_derived_base(headers: &HeaderMap) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if host.is_empty() || host.len() > 255 || host.bytes().any(|b| b < 0x21 || b == b'/') {
        return String::new();
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let scheme = if proto.eq_ignore_ascii_case("https") { "https" } else { "http" };
    format!("{scheme}://{host}")
}

fn absolute_or_relative(base_url: &str, path: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        path.to_string()
    } else {
        format!("{base}{path}")
    }
}

// ---------------------------------------------------------------------------
// Shared response helpers and errors
// ---------------------------------------------------------------------------

fn requested_env_slug(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_ENV_SLUG)
        .to_string()
}

fn insert_etag(response: &mut Response, etag: &str) {
    if let Ok(value) = HeaderValue::from_str(etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
}

fn insert_public_cors_and_safety(response: &mut Response) {
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response.headers_mut().insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("ETag, Last-Modified"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

fn not_modified_response(etag: &str, cache_control: &'static str) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    insert_etag(&mut response, etag);
    insert_public_cors_and_safety(&mut response);
    response
}

/// Weak comparison for `If-None-Match`: the weak/strong prefix is ignored as
/// required for cache validation, while the opaque quoted tag must match. A
/// comma-separated list and `*` are supported.
fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|candidate| {
            let candidate = candidate.trim();
            candidate == "*" || opaque_tag(candidate) == opaque_tag(etag)
        })
}

fn opaque_tag(tag: &str) -> &str {
    let tag = tag.trim();
    tag.strip_prefix("W/").unwrap_or(tag)
}

#[derive(Debug)]
enum ApiError {
    NotFound,
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::NotFound => {
                (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" }))).into_response()
            }
            ApiError::Internal(error) => {
                tracing::error!(error = %error, "public api handler failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "internal_error" })),
                )
                    .into_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_explicit_environment_slugs() {
        assert_eq!(requested_env_slug(None), "default");
        assert_eq!(requested_env_slug(Some("")), "default");
        assert_eq!(requested_env_slug(Some(" test ")), "test");
    }

    #[test]
    fn theme_parser_accepts_only_documented_values() {
        assert_eq!(parse_theme(None), Some(embed::Theme::Auto));
        assert_eq!(parse_theme(Some("light")), Some(embed::Theme::Light));
        assert_eq!(parse_theme(Some("dark")), Some(embed::Theme::Dark));
        assert_eq!(parse_theme(Some("auto")), Some(embed::Theme::Auto));
        assert_eq!(parse_theme(Some("blue")), None);
    }

    #[test]
    fn etag_matching_supports_lists_wildcard_and_weak_comparison() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("W/\"abc\", \"def\""),
        );
        assert!(etag_matches(&headers, "\"abc\""));
        assert!(etag_matches(&headers, "W/\"def\""));
        assert!(!etag_matches(&headers, "\"xyz\""));
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(etag_matches(&headers, "\"anything\""));
    }

    #[test]
    fn absolute_examples_fall_back_to_relative_paths() {
        assert_eq!(absolute_or_relative("", "/x"), "/x");
        assert_eq!(
            absolute_or_relative("https://example.test/", "/x"),
            "https://example.test/x"
        );
    }
}
