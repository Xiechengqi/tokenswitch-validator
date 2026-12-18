//! Login, logout, forced password change and TOTP binding flows
//! (PLAN §12, S1.6 + the security half of §9.6).

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Form,
};
use serde::Deserialize;

use super::{
    audit, origin_check_passed, render, ClientIp, SessionToken, WebError, WebState, ASSET_VERSION,
};
use crate::auth::{self, SessionInfo};
use crate::store;
use crate::util;

const TOTP_SECRET_KEY: &str = "admin_totp_secret";
/// Holding pen for a TOTP secret the user has scanned but not yet confirmed.
/// Login only honours `admin_totp_secret`, so an abandoned binding can never
/// lock anyone out.
const TOTP_PENDING_KEY: &str = "admin_totp_secret_pending";

const MIN_PASSWORD_LEN: usize = auth::MIN_PASSWORD_LEN;

// ---------------------------------------------------------------------------
// Login
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/login.html")]
struct LoginPage {
    asset_version: &'static str,
    error: String,
    totp: bool,
}

pub(crate) async fn login_page(State(state): State<WebState>) -> Result<Response, WebError> {
    let totp_configured = totp_configured(&state).await?;
    let page = LoginPage {
        asset_version: ASSET_VERSION,
        error: String::new(),
        totp: totp_configured,
    };
    Ok(render(&page)?.into_response())
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoginForm {
    password: String,
    #[serde(default)]
    totp: String,
}

pub(crate) async fn login_post(
    State(state): State<WebState>,
    ip: ClientIp,
    headers: axum::http::HeaderMap,
    Form(form): Form<LoginForm>,
) -> Result<Response, WebError> {
    if !origin_check_passed(&headers) {
        let body = crate::web::origin_rejection_body(&headers);
        return Ok((StatusCode::FORBIDDEN, body).into_response());
    }

    let now_secs = util::now_millis() / 1000;
    let generic_error = "密码或验证码错误 / Invalid credentials".to_string();

    // Login throttle: per-IP 5/min, global 20/15min with a 15min lockout.
    // The std-mutex guard must not live across an await (not Send), so the
    // decision is taken in a tight scope first.
    let blocked = {
        let throttle = state
            .app
            .login_throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        throttle.blocked_for(ip.0, now_secs)
    };
    if let Some(retry_after) = blocked {
        audit(&state, ip, "login_throttled", "login attempt while throttled").await;
        let page = LoginPage {
            asset_version: ASSET_VERSION,
            error: format!(
                "尝试次数过多，请 {} 秒后再试 / Too many attempts",
                retry_after
            ),
            totp: totp_configured(&state).await?,
        };
        return Ok((StatusCode::TOO_MANY_REQUESTS, render(&page)?.0).into_response());
    }

    let totp_configured = totp_configured(&state).await?;
    let ok = verify_credentials(&state, &form.password, &form.totp, totp_configured, now_secs as u64).await?;

    if !ok {
        state.app.login_throttle.lock().unwrap_or_else(|e| e.into_inner()).record_failure(ip.0, now_secs);
        audit(&state, ip, "login_failed", "password or TOTP rejected").await;
        let page = LoginPage {
            asset_version: ASSET_VERSION,
            error: generic_error,
            totp: totp_configured,
        };
        return Ok((StatusCode::UNAUTHORIZED, render(&page)?.0).into_response());
    }

    state.app.login_throttle.lock().unwrap_or_else(|e| e.into_inner()).record_success(ip.0);

    let must_change_password = state
        .app
        .db(|conn| auth::must_change_password(conn))
        .await?;
    let totp_pending = !totp_configured;
    let token = auth::new_session();
    {
        let mut sessions = state.app.sessions.write().await;
        sessions.insert(
            token.clone(),
            SessionInfo {
                created_at: now_secs,
                must_change_password,
                totp_pending,
            },
        );
    }
    audit(&state, ip, "login_success", "").await;

    let target = if must_change_password {
        "/admin/password"
    } else if totp_pending {
        "/admin/totp"
    } else {
        "/admin"
    };
    let mut response = Redirect::to(target).into_response();
    response.headers_mut().insert(
        axum::http::header::SET_COOKIE,
        auth::session_cookie(&token)
            .parse()
            .map_err(|e| WebError::internal(anyhow::anyhow!("cookie header: {e}")))?,
    );
    Ok(response)
}

/// Password verification against either the stored argon2id hash or, before
/// the first password change, the plaintext initial-password bootstrap. TOTP
/// is verified in the same step when configured so a login proves both
/// factors atomically.
async fn verify_credentials(
    state: &WebState,
    password: &str,
    totp_code: &str,
    totp_configured: bool,
    now_secs: u64,
) -> Result<bool, WebError> {
    // bootstrap_admin_password runs at startup and hashes even the initial
    // password into the settings table, so verification is uniform.
    let password = password.to_string();
    let password_ok = state
        .app
        .db(move |conn| auth::verify_login_password(conn, &password))
        .await?;
    if !password_ok {
        return Ok(false);
    }
    if !totp_configured {
        return Ok(true);
    }
    let secret = load_setting(state, TOTP_SECRET_KEY).await?.unwrap_or_default();
    Ok(auth::verify_totp(&secret, totp_code, now_secs, 1))
}

pub(crate) async fn logout_post(State(state): State<WebState>, headers: axum::http::HeaderMap) -> Response {
    if let Some(token) = super::cookie_value(&headers, auth::SESSION_COOKIE_NAME) {
        let token = token.to_string();
        state.app.sessions.write().await.remove(&token);
    }
    let mut response = Redirect::to("/login").into_response();
    let expired = format!(
        "{}=; Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
        auth::SESSION_COOKIE_NAME
    );
    if let Ok(v) = expired.parse() {
        response
            .headers_mut()
            .insert(axum::http::header::SET_COOKIE, v);
    }
    response
}

// ---------------------------------------------------------------------------
// Password change (forced on first login, voluntary afterwards)
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/password.html")]
struct PasswordPage {
    asset_version: &'static str,
    error: String,
    forced: bool,
}

/// Read the current session's flags. Presence is guaranteed by the auth
/// middleware; a vanished session (e.g. cleared by a concurrent password
/// change) is treated as fully forced so the safest page shows.
async fn session_flags(state: &WebState, token: &str) -> (bool, bool) {
    let sessions = state.app.sessions.read().await;
    match sessions.get(token) {
        Some(s) => (s.must_change_password, s.totp_pending),
        None => (true, true),
    }
}

pub(crate) async fn password_page(
    State(state): State<WebState>,
    axum::Extension(SessionToken(token)): axum::Extension<SessionToken>,
) -> Result<Response, WebError> {
    let (must_change, _) = session_flags(&state, &token).await;
    let page = PasswordPage {
        asset_version: ASSET_VERSION,
        error: String::new(),
        forced: must_change,
    };
    Ok(render(&page)?.into_response())
}

#[derive(Debug, Deserialize)]
pub(crate) struct PasswordForm {
    new_password: String,
    confirm_password: String,
}

pub(crate) async fn password_post(
    State(state): State<WebState>,
    ip: ClientIp,
    axum::Extension(SessionToken(token)): axum::Extension<SessionToken>,
    Form(form): Form<PasswordForm>,
) -> Result<Response, WebError> {
    let (must_change, _) = session_flags(&state, &token).await;
    let reject = |error: &str| -> Result<Response, WebError> {
        let page = PasswordPage {
            asset_version: ASSET_VERSION,
            error: error.to_string(),
            forced: must_change,
        };
        Ok((StatusCode::BAD_REQUEST, render(&page)?.0).into_response())
    };

    if form.new_password.len() < MIN_PASSWORD_LEN {
        return reject("新密码至少 8 个字符。");
    }
    if form.new_password != form.confirm_password {
        return reject("两次输入不一致。");
    }

    // argon2id hashing is CPU-heavy by design; run it inside the blocking
    // pool together with the settings write. change_password also clears the
    // must-change flag and deletes the plaintext bootstrap file.
    let data_dir = state.app.config.data_dir.clone();
    let new_password = form.new_password.clone();
    state
        .app
        .db(move |conn| auth::change_password(conn, &data_dir, &new_password))
        .await?;

    // Revoke every other session; the current one survives with the
    // bootstrap flag cleared so the forced TOTP flow can continue.
    {
        let mut sessions = state.app.sessions.write().await;
        let keys: Vec<String> = sessions.keys().cloned().collect();
        for key in keys {
            if key != token {
                sessions.remove(&key);
            }
        }
        if let Some(s) = sessions.get_mut(&token) {
            s.must_change_password = false;
            s.created_at = util::now_millis() / 1000;
        }
    }
    audit(&state, ip, "password_changed", "admin password changed").await;

    let totp_configured = totp_configured(&state).await?;
    let target = if totp_configured { "/admin" } else { "/admin/totp" };
    Ok(Redirect::to(target).into_response())
}

// ---------------------------------------------------------------------------
// TOTP binding (forced until configured, re-bindable afterwards)
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/totp.html")]
struct TotpPage {
    asset_version: &'static str,
    error: String,
    forced: bool,
    qr_svg: String,
    secret: String,
}

/// Fetch the pending secret or mint a fresh one. The pending key survives
/// reloads, so the QR code is stable while the user scans it.
async fn pending_totp_secret(state: &WebState) -> Result<String, WebError> {
    if let Some(existing) = load_setting(state, TOTP_PENDING_KEY).await? {
        if !existing.trim().is_empty() {
            return Ok(existing);
        }
    }
    let secret = auth::generate_totp_secret();
    let write = secret.clone();
    state
        .app
        .db(move |conn| store::set_setting(conn, TOTP_PENDING_KEY, &write))
        .await?;
    Ok(secret)
}

fn qr_svg(payload: &str) -> Result<String, WebError> {
    let code = qrcode::QrCode::new(payload.as_bytes())
        .map_err(|e| WebError::internal(anyhow::anyhow!("qr encode: {e}")))?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(196, 196)
        .build())
}

pub(crate) async fn totp_page(
    State(state): State<WebState>,
    axum::Extension(SessionToken(token)): axum::Extension<SessionToken>,
) -> Result<Response, WebError> {
    let (_, totp_pending) = session_flags(&state, &token).await;
    let secret = pending_totp_secret(&state).await?;
    let uri = auth::totp_uri(&secret, "TokenSwitch Validator", "admin");
    let page = TotpPage {
        asset_version: ASSET_VERSION,
        error: String::new(),
        forced: totp_pending,
        qr_svg: qr_svg(&uri)?,
        secret,
    };
    Ok(render(&page)?.into_response())
}

#[derive(Debug, Deserialize)]
pub(crate) struct TotpForm {
    code: String,
}

pub(crate) async fn totp_post(
    State(state): State<WebState>,
    ip: ClientIp,
    axum::Extension(SessionToken(token)): axum::Extension<SessionToken>,
    Form(form): Form<TotpForm>,
) -> Result<Response, WebError> {
    let (_, totp_pending) = session_flags(&state, &token).await;
    let secret = pending_totp_secret(&state).await?;
    let now_secs = (util::now_millis() / 1000) as u64;

    if !auth::verify_totp(&secret, &form.code, now_secs, 1) {
        let uri = auth::totp_uri(&secret, "TokenSwitch Validator", "admin");
        let page = TotpPage {
            asset_version: ASSET_VERSION,
            error: "验证码不对，请确认应用时间同步后重试。".to_string(),
            forced: totp_pending,
            qr_svg: qr_svg(&uri)?,
            secret,
        };
        return Ok((StatusCode::BAD_REQUEST, render(&page)?.0).into_response());
    }

    let confirmed = secret.clone();
    state
        .app
        .db(move |conn| {
            store::set_setting(conn, TOTP_SECRET_KEY, &confirmed)?;
            conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                rusqlite::params![TOTP_PENDING_KEY],
            )?;
            Ok(())
        })
        .await?;

    {
        let mut sessions = state.app.sessions.write().await;
        if let Some(s) = sessions.get_mut(&token) {
            s.totp_pending = false;
        }
    }
    audit(&state, ip, "totp_bound", "TOTP two-factor bound").await;
    Ok(Redirect::to("/admin").into_response())
}

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

pub(crate) async fn load_setting(state: &WebState, key: &str) -> Result<Option<String>, WebError> {
    let key = key.to_string();
    Ok(state
        .app
        .db(move |conn| store::get_setting(conn, &key))
        .await?)
}

pub(crate) async fn totp_configured(state: &WebState) -> Result<bool, WebError> {
    Ok(load_setting(state, TOTP_SECRET_KEY)
        .await?
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false))
}

/// Bootstrap the initial password material at router construction time so the
/// `data/admin-password` file exists from first boot (PLAN §12), not only
/// after the first login attempt. Never logs the password itself. Called once
/// from `web::router`; best-effort and deliberately silent on error — the
/// login flow repeats the same resolution lazily.
pub(crate) fn bootstrap_initial_password(state: &Arc<crate::AppState>) {
    let env_pw = std::env::var("TSV_ADMIN_PASSWORD").ok();
    let data_dir = state.config.data_dir.clone();
    let result = state
        .db
        .with(|conn| auth::bootstrap_admin_password(conn, &data_dir, env_pw.as_deref()));
    match result {
        Ok(auth::BootstrapStatus::Initialized(_)) => {
            tracing::info!(
                path = %state.config.data_dir.join(auth::INITIAL_PASSWORD_FILE).display(),
                "initial admin password installed (never logged); change it after first login"
            );
        }
        Ok(auth::BootstrapStatus::Existing) => {}
        Err(e) => {
            tracing::warn!(error = %e, "initial password bootstrap failed");
        }
    }
}
