//! Login, logout and forced password change flows
//! (PLAN §12, S1.6 + the security half of §9.6).

use askama::Template;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Form,
};
use serde::Deserialize;

use super::{audit, render, ClientIp, SessionToken, WebError, WebState, ASSET_VERSION};
use crate::auth::{self, SessionInfo};
use crate::util;

const MIN_PASSWORD_LEN: usize = auth::MIN_PASSWORD_LEN;

// ---------------------------------------------------------------------------
// Login
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/login.html")]
struct LoginPage {
    asset_version: &'static str,
    error: String,
}

pub(crate) async fn login_page(State(state): State<WebState>) -> Result<Response, WebError> {
    if !state.app.config.auth_enabled() {
        return Ok(Redirect::to("/admin").into_response());
    }
    let page = LoginPage {
        asset_version: ASSET_VERSION,
        error: String::new(),
    };
    Ok(render(&page)?.into_response())
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoginForm {
    password: String,
}

pub(crate) async fn login_post(
    State(state): State<WebState>,
    ip: ClientIp,
    Form(form): Form<LoginForm>,
) -> Result<Response, WebError> {
    if !state.app.config.auth_enabled() {
        return Ok(Redirect::to("/admin").into_response());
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
        audit(
            &state,
            ip,
            "login_throttled",
            "login attempt while throttled",
        )
        .await;
        let page = LoginPage {
            asset_version: ASSET_VERSION,
            error: format!(
                "尝试次数过多，请 {} 秒后再试 / Too many attempts",
                retry_after
            ),
        };
        return Ok((StatusCode::TOO_MANY_REQUESTS, render(&page)?.0).into_response());
    }

    let ok = verify_credentials(&state, &form.password).await?;

    if !ok {
        state
            .app
            .login_throttle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_failure(ip.0, now_secs);
        audit(&state, ip, "login_failed", "password rejected").await;
        let page = LoginPage {
            asset_version: ASSET_VERSION,
            error: generic_error,
        };
        return Ok((StatusCode::UNAUTHORIZED, render(&page)?.0).into_response());
    }

    state
        .app
        .login_throttle
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_success(ip.0);

    let must_change_password = state.app.db(auth::must_change_password).await?;
    let token = auth::new_session();
    {
        let mut sessions = state.app.sessions.write().await;
        sessions.insert(
            token.clone(),
            SessionInfo {
                created_at: now_secs,
                csrf: auth::new_session(),
                console: None,
                must_change_password,
            },
        );
    }
    audit(&state, ip, "login_success", "").await;

    let target = if must_change_password {
        "/admin/password"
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

/// Password verification against the stored argon2id hash. The bootstrap
/// password is hashed into the settings table at startup, so verification
/// is uniform.
async fn verify_credentials(state: &WebState, password: &str) -> Result<bool, WebError> {
    let password = password.to_string();
    Ok(state
        .app
        .db(move |conn| auth::verify_login_password(conn, &password))
        .await?)
}

pub(crate) async fn logout_post(
    State(state): State<WebState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(token) = super::cookie_value(&headers, auth::SESSION_COOKIE_NAME) {
        let token = token.to_string();
        state.app.sessions.write().await.remove(&token);
    }
    let target = if state.app.config.auth_enabled() {
        "/login"
    } else {
        "/admin"
    };
    let mut response = Redirect::to(target).into_response();
    let expired = auth::clear_session_cookie();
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

/// Read the current session's must-change flag. Presence is guaranteed by
/// the auth middleware; a vanished session (e.g. cleared by a concurrent
/// password change) is treated as forced so the safest page shows.
async fn session_must_change(state: &WebState, token: &str) -> bool {
    let sessions = state.app.sessions.read().await;
    sessions
        .get(token)
        .map(|s| s.must_change_password)
        .unwrap_or(true)
}

pub(crate) async fn password_page(
    State(state): State<WebState>,
    axum::Extension(SessionToken(token)): axum::Extension<SessionToken>,
) -> Result<Response, WebError> {
    if !state.app.config.auth_enabled() {
        return Ok(Redirect::to("/admin").into_response());
    }
    let must_change = session_must_change(&state, &token).await;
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
    if !state.app.config.auth_enabled() {
        return Ok(Redirect::to("/admin").into_response());
    }
    let must_change = session_must_change(&state, &token).await;
    let reject = |error: &str| -> Result<Response, WebError> {
        let page = PasswordPage {
            asset_version: ASSET_VERSION,
            error: error.to_string(),
            forced: must_change,
        };
        Ok((StatusCode::BAD_REQUEST, render(&page)?.0).into_response())
    };

    if let Err(error) = validate_password_pair(&form.new_password, &form.confirm_password) {
        return reject(error);
    }
    apply_password_change(&state, &token, &form.new_password).await?;
    audit(&state, ip, "password_changed", "admin password changed").await;

    Ok(Redirect::to("/admin").into_response())
}

fn validate_password_pair(new_password: &str, confirm_password: &str) -> Result<(), &'static str> {
    if new_password.len() < MIN_PASSWORD_LEN {
        return Err("新密码至少 8 个字符。");
    }
    if new_password != confirm_password {
        return Err("两次输入不一致。");
    }
    Ok(())
}

/// Write the new password hash and keep only the calling session alive with
/// its bootstrap flag cleared. argon2id hashing is CPU-heavy by design, so
/// the settings write runs inside the blocking pool. change_password also
/// deletes the plaintext bootstrap file.
async fn apply_password_change(
    state: &WebState,
    token: &str,
    new_password: &str,
) -> Result<(), WebError> {
    let data_dir = state.app.config.data_dir.clone();
    let new_password = new_password.to_string();
    state
        .app
        .db(move |conn| auth::change_password(conn, &data_dir, &new_password))
        .await?;

    // Revoke every other session; the current one survives with the
    // bootstrap flag cleared.
    let mut sessions = state.app.sessions.write().await;
    let keys: Vec<String> = sessions.keys().cloned().collect();
    for key in keys {
        if key != token {
            sessions.remove(&key);
        }
    }
    if let Some(s) = sessions.get_mut(token) {
        s.must_change_password = false;
        s.console = None;
        s.csrf = auth::new_session();
        s.created_at = util::now_millis() / 1000;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sidebar password modal: lazy fragment + JSON submit
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "web/password_modal.html")]
struct PasswordModal {
    auth_enabled: bool,
}

/// Body fragment for the sidebar password dialog. In passwordless mode there
/// is no login to protect, so the fragment explains instead of offering a
/// useless form.
pub(crate) async fn password_modal_get(
    State(state): State<WebState>,
) -> Result<Response, WebError> {
    let page = PasswordModal {
        auth_enabled: state.app.config.auth_enabled(),
    };
    Ok(render(&page)?.into_response())
}

pub(crate) async fn password_modal_post(
    State(state): State<WebState>,
    ip: ClientIp,
    axum::Extension(SessionToken(token)): axum::Extension<SessionToken>,
    Form(form): Form<PasswordForm>,
) -> Result<Response, WebError> {
    let json = |ok: bool, error: &str, status: StatusCode| {
        (
            status,
            [("content-type", "application/json")],
            serde_json::json!({ "ok": ok, "error": error }).to_string(),
        )
            .into_response()
    };
    if !state.app.config.auth_enabled() {
        return Ok(json(
            false,
            "当前为免密模式，未启用登录认证。",
            StatusCode::BAD_REQUEST,
        ));
    }
    if let Err(error) = validate_password_pair(&form.new_password, &form.confirm_password) {
        return Ok(json(false, error, StatusCode::BAD_REQUEST));
    }
    apply_password_change(&state, &token, &form.new_password).await?;
    audit(
        &state,
        ip,
        "password_changed",
        "admin password changed via sidebar modal",
    )
    .await;
    Ok(json(true, "", StatusCode::OK))
}
