//! Public, unauthenticated API surface.
//!
//! The integration contract is intentionally the same shape as `web::router`:
//! this function builds its own small state wrapper, calls `.with_state`
//! internally and returns a `Router<()>` that `main.rs` can merge without the
//! integration layer knowing about rate-limiter state.

pub(crate) mod data;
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
const SVG_CACHE_CONTROL: &str = "no-cache";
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
        .route("/embed/matrix.md", get(public_matrix_md))
        .route("/embed/failures.md", get(public_failures_md))
        .route("/llms.txt", get(llms_txt))
        .route("/robots.txt", get(robots_txt))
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
    let slug = resolve_env_slug(&state.app, query.env.as_deref()).await?;
    if !store::valid_slug(&slug) {
        return Err(ApiError::NotFound);
    }
    let Some(bundle) = load_public_matrix_bundle(&state.app, &slug).await? else {
        return Err(ApiError::NotFound);
    };

    let snapshot = snapshot(&bundle, util::now_millis());
    let public = snapshot.to_public(&bundle.environment, &bundle.settings);
    let etag = json_etag(&bundle.environment, &bundle.settings, &snapshot);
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
    snapshot: &crate::matrix::MatrixSnapshot,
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
            &snapshot
                .cells
                .iter()
                .map(|c| if c.stale { '1' } else { '0' })
                .collect::<String>(),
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
    let (public_environment_count,last_run_finished_at,active_runs) = state.app.db(|conn| {
        let count:i64=conn.query_row("SELECT count(*) FROM environments WHERE public=1",[],|row|row.get(0))?;
        let (latest,active):(Option<i64>,i64)=conn.query_row("SELECT max(c.finished_at),count(*) FILTER (WHERE c.status='running') FROM current_results c JOIN environments e ON e.id=c.environment_id JOIN agents a ON a.id=c.agent_id JOIN providers p ON p.id=c.provider_id WHERE e.public AND a.public AND p.public AND a.enabled AND p.enabled AND c.cli_mode='default'",[],|row|Ok((row.get(0)?,row.get(1)?)))?;
        Ok((count,latest,active))
    }).await?;
    let environment_count = public_environment_count;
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
    let slug = match resolve_env_slug(&state.app, query.env.as_deref()).await {
        Ok(slug) => slug,
        Err(error) => {
            tracing::error!(error = ?error, "environment resolution failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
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
        &bundle.providers,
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
        None => Some(embed::Theme::Light),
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
// Machine-readable matrix for crawlers and AI agents
// ---------------------------------------------------------------------------

async fn public_matrix_md(
    State(state): State<ApiState>,
    Query(query): Query<EmbedQuery>,
    headers: HeaderMap,
) -> Response {
    let slug = match resolve_env_slug(&state.app, query.env.as_deref()).await {
        Ok(slug) => slug,
        Err(error) => {
            tracing::error!(error = ?error, "environment resolution failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    if !store::valid_slug(&slug) {
        return md_not_found_response();
    }

    let bundle = match load_public_matrix_bundle(&state.app, &slug).await {
        Ok(Some(bundle)) => bundle,
        Ok(None) => return md_not_found_response(),
        Err(error) => {
            tracing::error!(error = %error, "public matrix markdown data load failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    let snapshot = snapshot(&bundle, util::now_millis());
    let input = embed_input(
        &snapshot,
        &bundle.environment,
        &bundle.settings,
        &bundle.providers,
    );
    // Same input influences as the SVG; the theme seed is fixed because the
    // Markdown representation is themeless.
    let etag = embed::etag_for_input(&input, embed::Theme::Light);
    if etag_matches(&headers, &etag) {
        return not_modified_response(&etag, SVG_CACHE_CONTROL);
    }

    let mut response = (StatusCode::OK, embed::render_markdown(&input)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(SVG_CACHE_CONTROL),
    );
    insert_etag(&mut response, &etag);
    insert_public_cors_and_safety(&mut response);
    response
}

/// Same privacy rule as the 404 SVG: unknown and unpublished environments
/// produce one identical small answer.
fn md_not_found_response() -> Response {
    let mut response = (
        StatusCode::NOT_FOUND,
        "matrix not found
",
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    insert_public_cors_and_safety(&mut response);
    response
}

// ---------------------------------------------------------------------------
// Failure report for AI-assisted troubleshooting
// ---------------------------------------------------------------------------

/// `/embed/failures.md` — every currently non-passing combination with
/// per-step results and redacted error details. Assembly follows the same
/// privacy discipline as the matrix: the renderer input structurally cannot
/// carry keys, endpoints, command lines or raw output excerpts, and the
/// operator's `public_show_models` choice is respected.
async fn public_failures_md(
    State(state): State<ApiState>,
    Query(query): Query<EmbedQuery>,
    headers: HeaderMap,
) -> Response {
    let slug = match resolve_env_slug(&state.app, query.env.as_deref()).await {
        Ok(slug) => slug,
        Err(error) => {
            tracing::error!(error = ?error, "environment resolution failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    if !store::valid_slug(&slug) {
        return md_not_found_response();
    }

    let bundle = match load_public_matrix_bundle(&state.app, &slug).await {
        Ok(Some(bundle)) => bundle,
        Ok(None) => return md_not_found_response(),
        Err(error) => {
            tracing::error!(error = %error, "public failure report data load failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    let snapshot = snapshot(&bundle, util::now_millis());

    // Cells whose latest conclusion is abnormal. Queued/running/cancelled are
    // transients or operator actions, not compatibility failures.
    let failing: Vec<&crate::matrix::MatrixCell> = snapshot
        .cells
        .iter()
        .filter(|cell| {
            matches!(
                cell.status,
                crate::matrix::MatrixCellStatus::Fail
                    | crate::matrix::MatrixCellStatus::Partial
                    | crate::matrix::MatrixCellStatus::Inconclusive
            ) && cell.result.is_some()
        })
        .collect();

    let cell_ids: Vec<i64> = failing
        .iter()
        .filter_map(|cell| cell.result.as_ref().map(|result| result.id))
        .collect();

    // Steps of exactly those latest cell results, plus the CLI mode which the
    // snapshot does not carry. Never select private diagnostic text.
    let step_rows = match state
        .app
        .db(move |conn| {
            if cell_ids.is_empty() {
                return Ok((Vec::new(), std::collections::HashMap::new()));
            }
            let placeholders = cell_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let params: Vec<&dyn rusqlite::ToSql> = cell_ids
                .iter()
                .map(|id| id as &dyn rusqlite::ToSql)
                .collect();

            let mut steps_stmt = conn.prepare(&format!(
                "SELECT cell_result_id, scenario, status, reason_code, '', attempts, exit_code, duration_ms \
                 FROM scenario_results WHERE cell_result_id IN ({placeholders}) ORDER BY cell_result_id, id"
            ))?;
            let steps = steps_stmt
                .query_map(params.as_slice(), |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let mut modes_stmt = conn.prepare(&format!(
                "SELECT id, cli_mode FROM cell_results WHERE id IN ({placeholders})"
            ))?;
            let modes: std::collections::HashMap<i64, String> = modes_stmt
                .query_map(params.as_slice(), |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .collect();
            Ok((steps, modes))
        })
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::error!(error = %error, "public failure report steps load failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    let (steps, cli_modes) = step_rows;

    let show_models = bundle.settings.public_show_models;
    let mut entries = Vec::new();
    for cell in &failing {
        let Some(result) = cell.result.as_ref() else {
            continue;
        };
        let agent_name = snapshot
            .rows
            .iter()
            .find(|row| row.agent_id == cell.agent_id)
            .map(|row| row.name.clone())
            .unwrap_or_else(|| cell.agent_key.clone());
        let provider_name = snapshot
            .cols
            .iter()
            .find(|col| col.provider_id == cell.provider_id)
            .map(|col| col.name.clone())
            .unwrap_or_else(|| cell.provider_key.clone());
        let status = match cell.status {
            crate::matrix::MatrixCellStatus::Partial => "partial pass",
            crate::matrix::MatrixCellStatus::Fail => "fail",
            _ => "error",
        };

        let mut entry_steps = Vec::new();
        for row in steps.iter().filter(|row| row.0 == result.id) {
            entry_steps.push(embed::FailureStep {
                scenario: row.1.clone(),
                status: row.2.clone(),
                reason_code: if crate::matrix::is_public_reason_code(&row.3) {
                    row.3.clone()
                } else {
                    "unknown".into()
                },
                detail: row.4.clone(),
                attempts: row.5,
                exit_code: row.6,
                duration_ms: row.7,
            });
        }

        entries.push(embed::FailureEntry {
            agent_name,
            agent_version: result.agent_version.clone(),
            provider_name,
            status: status.to_string(),
            stale: cell.stale,
            regressed: cell.regressed,
            protocol: result.protocol.clone(),
            cli_mode: cli_modes.get(&result.id).cloned().unwrap_or_default(),
            model: if show_models {
                result.model.clone()
            } else {
                String::new()
            },
            run_id: result.run_id,
            tested_at: result.finished_at.or(result.started_at),
            steps: entry_steps,
        });
    }

    let input = embed::FailureReportInput {
        env_name: bundle.environment.name.clone(),
        generated_at: chrono::Utc::now(),
        stale_after_days: bundle.settings.stale_after_days.max(0) as u32,
        entries,
    };

    let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let stale_after = bundle.settings.stale_after_days.to_string();
    let etag = embed::etag_for(
        bundle.environment.revision.max(0) as u64,
        embed::Theme::Light,
        &[
            "failures-md",
            day.as_str(),
            stale_after.as_str(),
            &show_models.to_string(),
            &failing
                .iter()
                .map(|c| if c.stale { '1' } else { '0' })
                .collect::<String>(),
        ],
    );
    if etag_matches(&headers, &etag) {
        return not_modified_response(&etag, SVG_CACHE_CONTROL);
    }

    let mut response = (StatusCode::OK, embed::render_failures_markdown(&input)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(SVG_CACHE_CONTROL),
    );
    insert_etag(&mut response, &etag);
    insert_public_cors_and_safety(&mut response);
    response
}

/// `llms.txt` — the discovery hub agents actually read. Absolute URLs follow
/// the same pinned → configured → request-host chain as the landing page.
async fn llms_txt(State(state): State<ApiState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let (selected_slug, settings_base_url) = state
        .app
        .db(|conn| {
            let settings = store::load_settings(conn)?;
            let environments: Vec<_> = store::list_environments(conn)?
                .into_iter()
                .filter(|env| env.public)
                .collect();
            let configured = settings.default_public_env.trim();
            let selected = environments
                .iter()
                .find(|environment| !configured.is_empty() && environment.slug == configured)
                .or_else(|| {
                    environments
                        .iter()
                        .find(|environment| environment.slug == DEFAULT_ENV_SLUG)
                })
                .or_else(|| environments.first());

            let stored_public_base_url = store::get_setting(conn, "public_base_url")?
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            Ok::<_, anyhow::Error>((
                selected.map(|environment| environment.slug.clone()),
                stored_public_base_url,
            ))
        })
        .await?;

    let mut base_url =
        settings_base_url.unwrap_or_else(|| state.app.config.public_base_url.trim().to_string());
    if base_url.is_empty() {
        base_url = util::host_derived_base(&headers);
    }
    let base = base_url.trim_end_matches('/');

    let mut text = String::with_capacity(1024);
    text.push_str("# TokenSwitch Validator\n\n");
    text.push_str(
        "> Live compatibility matrix of agent CLI and LLM provider combinations validated through TokenSwitch: which combinations currently pass the TokenSwitch validation scenarios.\n\n",
    );
    if selected_slug.is_some() {
        text.push_str("## Machine-readable data\n\n");
        text.push_str(&format!(
            "- [Compatibility matrix (Markdown)]({base}/embed/matrix.md): live agent × provider validation status as a plain Markdown table with fixed vocabulary\n",
        ));
        text.push_str(&format!(
            "- [Failure report (Markdown)]({base}/embed/failures.md): non-passing combinations with per-step results and redacted error details, for client/router troubleshooting\n",
        ));
        text.push_str(&format!(
            "- [Compatibility matrix (JSON)]({base}/api/v1/matrix): the same matrix as structured JSON\n",
        ));
        text.push_str(&format!(
            "- [Compatibility matrix (SVG)]({base}/embed/matrix.svg): embeddable visual rendering of the same matrix\n",
        ));
        text.push_str(&format!(
            "- [Service status (JSON)]({base}/api/v1/status): validator health and run activity\n\n",
        ));
    }
    text.push_str("## Project\n\n");
    text.push_str("- [TokenSwitch website](https://tokenswitch.org/): project homepage\n");
    text.push_str("- [TokenSwitch on X](https://x.com/tokenswitch): project updates\n");

    let mut response = (StatusCode::OK, text).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(SVG_CACHE_CONTROL),
    );
    insert_public_cors_and_safety(&mut response);
    Ok(response)
}

/// Deliberate crawler stance: everything public is allowed, the admin UI is
/// not crawlable content (and is auth-gated anyway).
async fn robots_txt() -> Response {
    let mut response = (
        StatusCode::OK,
        "User-agent: *\nDisallow: /admin\n".to_string(),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    response
}

// ---------------------------------------------------------------------------
// Public landing page
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/public_index.html")]
struct PublicIndexTemplate {
    coverage: String,
    results: Vec<(String, String, String)>,
    env_slug: String,
    preview_light_src: String,
    json_url: String,
    status_url: String,
    markdown_snippet: String,
    img_snippet: String,
    iframe_snippet: String,
    theme_snippet: String,
    has_public_env: bool,
}

struct LandingData {
    env_slug: String,
    has_public_env: bool,
    public_base_url: String,
}

async fn public_index(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let data = state
        .app
        .db(|conn| {
            let settings = store::load_settings(conn)?;
            let environments: Vec<_> = store::list_environments(conn)?
                .into_iter()
                .filter(|env| env.public)
                .collect();
            let public_environments: Vec<&crate::models::Environment> =
                environments.iter().collect();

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
        base_url = util::host_derived_base(&headers);
    }
    let landing = LandingData {
        env_slug: selected_slug
            .clone()
            .unwrap_or_else(|| DEFAULT_ENV_SLUG.to_string()),
        has_public_env: selected_slug.is_some(),
        public_base_url: base_url,
    };

    let mut template = landing_template(&landing);
    if landing.has_public_env {
        if let Some(bundle) = load_public_matrix_bundle(&state.app, &landing.env_slug).await? {
            let snap = snapshot(&bundle, util::now_millis());
            let mut fresh = 0;
            let mut eligible = 0;
            let mut stale = 0;
            let mut latest = 0;
            for cell in snap.cells.iter().filter(|c| c.availability.is_runnable()) {
                eligible += 1;
                if cell.stale {
                    stale += 1;
                }
                if let Some(result) = &cell.result {
                    latest = latest.max(result.tested_at());
                    if !cell.stale && crate::matrix::conclusion_rank(result.status).is_some() {
                        fresh += 1;
                    }
                    template.results.push((
                        cell.agent_key.clone(),
                        cell.provider_key.clone(),
                        format!(
                            "{}{}",
                            result.status.label(),
                            if cell.stale { " · 已过期" } else { "" }
                        ),
                    ));
                }
            }
            template.coverage = format!(
                "有效结论 {fresh} / {eligible} · 过期 {stale} · 最近实测 {}",
                if latest == 0 {
                    "暂无".to_string()
                } else {
                    format!("{} UTC", util::format_time(latest, 0))
                }
            );
        }
    }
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
    let matrix_path = format!("/embed/matrix.svg?env={slug}&theme=light");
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
    let theme_snippet = format!(
        "<picture>\n  <source media=\"(prefers-color-scheme: dark)\" srcset=\"{matrix_dark_url}\">\n  <img src=\"{matrix_light_url}\" alt=\"TokenSwitch compatibility matrix\">\n</picture>"
    );

    PublicIndexTemplate {
        coverage: String::new(),
        results: Vec::new(),
        env_slug: slug.clone(),
        // The live preview always renders same-origin: a pinned canonical
        // base URL belongs in the copy-paste snippets, not in the preview a
        // visitor may be reading through a completely different host or IP.
        preview_light_src: matrix_light_path,
        json_url,
        status_url,
        markdown_snippet,
        img_snippet,
        iframe_snippet,
        theme_snippet,
        has_public_env: data.has_public_env,
    }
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

#[cfg(test)]
fn requested_env_slug(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_ENV_SLUG)
        .to_string()
}

/// Bare-URL environment resolution: with a single Router upstream there is
/// exactly one meaningful environment, so the `env` parameter is optional
/// everywhere. Selection mirrors the landing page: the configured default,
/// then the conventional `default` slug, then the first environment. When the
/// parameter is present it wins unchanged.
async fn resolve_env_slug(state: &AppState, raw: Option<&str>) -> Result<String, ApiError> {
    if let Some(explicit) = raw.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(explicit.to_string());
    }
    state
        .db(|conn| {
            let settings = store::load_settings(conn)?;
            let environments: Vec<_> = store::list_environments(conn)?
                .into_iter()
                .filter(|env| env.public)
                .collect();
            let configured = settings.default_public_env.trim();
            let selected = environments
                .iter()
                .find(|environment| !configured.is_empty() && environment.slug == configured)
                .or_else(|| {
                    environments
                        .iter()
                        .find(|environment| environment.slug == DEFAULT_ENV_SLUG)
                })
                .or_else(|| environments.first());
            Ok(selected
                .map(|environment| environment.slug.clone())
                .unwrap_or_else(|| DEFAULT_ENV_SLUG.to_string()))
        })
        .await
        .map_err(ApiError::Internal)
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
        assert_eq!(parse_theme(None), Some(embed::Theme::Light));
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
