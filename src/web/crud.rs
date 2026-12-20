//! Settings CRUD: environments, agents, providers, targets and the general
//! settings form (PLAN §9.6, S1.9–S1.12).

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use serde::Deserialize;

use super::{audit, rel_time, render, ClientIp, FlashQuery, WebError, WebState, ASSET_VERSION};
use crate::models::{
    Agent, Environment, KeyUpdate, Machine, OutputFormat, Protocol, Provider, Scenario, Target,
};
use crate::router_client::{DeviceIdentity, RouterClient};
use crate::router_import::{self, ImportReport};
use crate::store;
use crate::util;

// ---------------------------------------------------------------------------
// Small shared pieces
// ---------------------------------------------------------------------------

fn saved_redirect(to: &str) -> Response {
    let sep = if to.contains('?') { '&' } else { '?' };
    Redirect::to(&format!("{}{}saved=1", to, sep)).into_response()
}

/// Keys and slugs are URL identifiers (they end up in embed URLs), so they
/// get the same charset treatment as environment slugs, with a longer budget.
fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn checkbox(v: &Option<String>) -> bool {
    v.is_some()
}

fn is_unique_violation(e: &anyhow::Error) -> bool {
    e.to_string().contains("UNIQUE constraint failed")
}

/// Last 4 characters of a saved secret, for the "••••a1b2" hint. Never more
/// than half the secret and never anything when shorter than 8 chars.
fn key_tail(secret: &str) -> String {
    if secret.len() < 8 {
        return String::new();
    }
    secret
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

// ===========================================================================
// Environments
// ===========================================================================

#[derive(Template)]
#[template(path = "web/environments.html")]
struct EnvironmentsPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    envs: Vec<EnvironmentRow>,
}

struct EnvironmentRow {
    id: i64,
    name: String,
    slug: String,
    router_url: String,
    allow_inference: bool,
    public: bool,
    revision: i64,
}

pub(crate) async fn environments_list(
    State(state): State<WebState>,
    Query(flash): Query<FlashQuery>,
) -> Result<Response, WebError> {
    let envs = state.app.db(|conn| store::list_environments(conn)).await?;
    let page = EnvironmentsPage {
        nav: "providers",
        asset_version: ASSET_VERSION,
        toast: flash.toast("已保存"),
        envs: envs
            .into_iter()
            .map(|e| EnvironmentRow {
                id: e.id,
                name: e.name,
                slug: e.slug,
                router_url: e.router_url,
                allow_inference: e.allow_inference,
                public: e.public,
                revision: e.revision,
            })
            .collect(),
    };
    Ok(render(&page)?.into_response())
}

#[derive(Template)]
#[template(path = "web/environment_form.html")]
struct EnvironmentFormPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    is_new: bool,
    error: String,
    form_action: String,
    name: String,
    slug: String,
    slug_locked: bool,
    sort_order: i64,
    allow_inference: bool,
    router_url: String,
    admin_email: String,
    default_base_url: String,
    has_key: bool,
    key_tail: String,
    has_token: bool,
    token_tail: String,
    public: bool,
    public_title: String,
    public_title_en: String,
    notes: String,
}

impl EnvironmentFormPage {
    fn blank() -> Self {
        EnvironmentFormPage {
            nav: "providers",
            asset_version: ASSET_VERSION,
            toast: String::new(),
            is_new: true,
            error: String::new(),
            form_action: "/admin/environments/new".to_string(),
            name: String::new(),
            slug: String::new(),
            slug_locked: false,
            sort_order: 0,
            allow_inference: true,
            router_url: String::new(),
            admin_email: String::new(),
            default_base_url: String::new(),
            has_key: false,
            key_tail: String::new(),
            has_token: false,
            token_tail: String::new(),
            public: false,
            public_title: String::new(),
            public_title_en: String::new(),
            notes: String::new(),
        }
    }

    fn from_env(env: &Environment) -> Self {
        let mut page = EnvironmentFormPage::blank();
        page.is_new = false;
        page.form_action = format!("/admin/environments/{}", env.id);
        page.name = env.name.clone();
        page.slug = env.slug.clone();
        page.slug_locked = env.public;
        page.sort_order = env.sort_order;
        page.allow_inference = env.allow_inference;
        page.router_url = env.router_url.clone();
        page.admin_email = env.admin_email.clone();
        page.default_base_url = env.default_base_url.clone();
        page.has_key = !env.default_api_key.is_empty();
        page.key_tail = key_tail(&env.default_api_key);
        page.has_token = !env.read_token.is_empty();
        page.token_tail = key_tail(&env.read_token);
        page.public = env.public;
        page.public_title = env.public_title.clone();
        page.public_title_en = env.public_title_en.clone();
        page.notes = env.notes.clone();
        page
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct EnvironmentForm {
    name: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    allow_inference: Option<String>,
    #[serde(default)]
    router_url: String,
    #[serde(default)]
    admin_email: String,
    #[serde(default)]
    admin_password: String,
    #[serde(default)]
    connect_import: Option<String>,
    #[serde(default)]
    sync_import: Option<String>,
    #[serde(default)]
    default_base_url: String,
    #[serde(default)]
    default_api_key: String,
    #[serde(default)]
    default_api_key_clear: Option<String>,
    #[serde(default)]
    read_token: String,
    #[serde(default)]
    read_token_clear: Option<String>,
    #[serde(default)]
    public: Option<String>,
    #[serde(default)]
    public_title: String,
    #[serde(default)]
    public_title_en: String,
    #[serde(default)]
    notes: String,
}

fn slugify(text: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in text.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').chars().take(32).collect()
}

fn router_host(router_url: &str) -> Option<String> {
    url::Url::parse(router_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
}

fn derive_environment_slug(form: &EnvironmentForm) -> String {
    let explicit = form.slug.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    if let Some(host) = router_host(&form.router_url) {
        let host = host.trim_start_matches("www.").trim_start_matches("router.").trim_start_matches("api.");
        let first = host.split('.').next().unwrap_or(host);
        let slug = slugify(if first.is_empty() { host } else { first });
        if !slug.is_empty() {
            return slug;
        }
    }
    let slug = slugify(&form.name);
    if !slug.is_empty() {
        return slug;
    }
    "environment".to_string()
}

fn derive_environment_name(form: &EnvironmentForm) -> String {
    let explicit = form.name.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    router_host(&form.router_url).unwrap_or_else(|| "Router 环境".to_string())
}

/// Shared validation; the returned error message is user-facing Chinese.
fn validate_environment_form(form: &EnvironmentForm, slug: &str) -> Result<(), String> {
    if derive_environment_name(form).is_empty() {
        return Err("名称不能为空。".to_string());
    }
    if !store::valid_slug(slug) {
        return Err("slug 只能用小写字母、数字和连字符，最长 32。".to_string());
    }
    for (label, url) in [
        ("Router 地址", form.router_url.trim()),
        ("默认推理地址", form.default_base_url.trim()),
    ] {
        if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(format!("{} 要以 http:// 或 https:// 开头。", label));
        }
    }
    if checkbox(&form.connect_import) {
        if form.router_url.trim().is_empty() {
            return Err("连接并导入前要填 Router 地址。".to_string());
        }
        if form.admin_email.trim().is_empty() || !form.admin_email.trim().contains('@') {
            return Err("连接并导入前要填 Router 管理员邮箱。".to_string());
        }
        if form.admin_password.trim().is_empty() {
            return Err("连接并导入要输入 Router 管理员密码；密码只用于本次登录，不会保存。".to_string());
        }
    }
    Ok(())
}

fn environment_model(id: i64, form: &EnvironmentForm, slug: &str, revision: i64) -> Environment {
    Environment {
        id,
        slug: slug.to_string(),
        name: derive_environment_name(form),
        router_url: form.router_url.trim().to_string(),
        admin_email: form.admin_email.trim().to_string(),
        default_base_url: form.default_base_url.trim().to_string(),
        default_api_key: String::new(), // secret: write-only via KeyUpdate
        read_token: String::new(),
        allow_inference: checkbox(&form.allow_inference),
        public: checkbox(&form.public),
        public_title: form.public_title.trim().to_string(),
        public_title_en: form.public_title_en.trim().to_string(),
        revision,
        notes: form.notes.clone(),
        sort_order: form.sort_order,
    }
}

pub(crate) async fn environment_new(State(_state): State<WebState>) -> Result<Response, WebError> {
    Ok(render(&EnvironmentFormPage::blank())?.into_response())
}


#[derive(Template)]
#[template(path = "web/environment_import.html")]
struct EnvironmentImportPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    environment_id: i64,
    environment_name: String,
    report: ImportReport,
}

fn environment_page_from_form(form: &EnvironmentForm, slug: &str, existing: Option<&Environment>) -> EnvironmentFormPage {
    let mut page = existing
        .map(EnvironmentFormPage::from_env)
        .unwrap_or_else(EnvironmentFormPage::blank);
    page.name = form.name.clone();
    page.slug = slug.to_string();
    page.sort_order = form.sort_order;
    page.allow_inference = checkbox(&form.allow_inference);
    page.router_url = form.router_url.clone();
    page.admin_email = form.admin_email.clone();
    page.default_base_url = form.default_base_url.clone();
    page.public = checkbox(&form.public);
    page.public_title = form.public_title.clone();
    page.public_title_en = form.public_title_en.clone();
    page.notes = form.notes.clone();
    page
}

fn router_device_secret_key(env_id: i64) -> String {
    format!("router_device_secret.{env_id}")
}

fn router_device_id_key(env_id: i64) -> String {
    format!("router_device_id.{env_id}")
}

fn router_refresh_token_key(env_id: i64) -> String {
    format!("router_refresh_token.{env_id}")
}

fn router_last_sync_at_key(env_id: i64) -> String {
    format!("router_last_sync_at.{env_id}")
}

fn router_last_sync_status_key(env_id: i64) -> String {
    format!("router_last_sync_status.{env_id}")
}

fn router_last_sync_detail_key(env_id: i64) -> String {
    format!("router_last_sync_detail.{env_id}")
}

async fn record_router_sync(state: &WebState, env_id: i64, status: &str, detail: &str) {
    let at_key = router_last_sync_at_key(env_id);
    let status_key = router_last_sync_status_key(env_id);
    let detail_key = router_last_sync_detail_key(env_id);
    let now = util::now_millis().to_string();
    let status = status.to_string();
    let detail = detail.chars().take(240).collect::<String>();
    let result = state
        .app
        .db(move |conn| {
            store::set_setting(conn, &at_key, &now)?;
            store::set_setting(conn, &status_key, &status)?;
            store::set_setting(conn, &detail_key, &detail)?;
            Ok(())
        })
        .await;
    if let Err(err) = result {
        tracing::warn!(error = %err, "router sync status write failed");
    }
}

fn import_success_detail(report: &ImportReport) -> String {
    format!(
        "读取 share {} 个；卡片新建 {}、更新 {}，目标刷新 {}，跳过 {}",
        report.shares_total,
        report.cards_created,
        report.cards_updated,
        report.targets_refreshed,
        report.skipped.len()
    )
}

async fn store_router_refresh_token(state: &WebState, env_id: i64, refresh_token: &str) -> anyhow::Result<()> {
    let key = router_refresh_token_key(env_id);
    let value = refresh_token.to_string();
    state
        .app
        .db(move |conn| store::set_setting(conn, &key, &value))
        .await
}

async fn ensure_router_device(state: &WebState, env_id: i64) -> anyhow::Result<DeviceIdentity> {
    let secret_key = router_device_secret_key(env_id);
    let stored = state
        .app
        .db({
            let secret_key = secret_key.clone();
            move |conn| store::get_setting(conn, &secret_key)
        })
        .await?;
    if let Some(encoded) = stored.as_deref().filter(|value| !value.trim().is_empty()) {
        if let Ok(identity) = DeviceIdentity::from_secret_base64(encoded) {
            return Ok(identity);
        }
    }
    let identity = DeviceIdentity::generate();
    let encoded = identity.secret_base64();
    state
        .app
        .db(move |conn| store::set_setting(conn, &secret_key, &encoded))
        .await?;
    Ok(identity)
}

async fn import_with_access_token(state: &WebState, env: &Environment, access_token: &str) -> anyhow::Result<ImportReport> {
    let client = RouterClient::new(&env.router_url)?;
    let api_token = client.get_or_reset_api_token(access_token).await?;
    let shares = client.list_shares(access_token).await?;
    let routing = client.model_routing(access_token).await?;
    let share_ids: std::collections::HashSet<&str> = shares
        .iter()
        .map(|share| share.share_id.as_str())
        .chain(routing.iter().map(|share| share.share_id.as_str()))
        .collect();
    let shares_total = share_ids.len();
    let now = util::now_millis();
    let plan = router_import::plan_cards(&shares, &routing, now);
    let env_for_apply = env.clone();
    let mut report = state
        .app
        .db(move |conn| router_import::apply_import(conn, &env_for_apply, &plan, &api_token, now))
        .await?;
    report.shares_total = shares_total;
    if report.cards.is_empty() {
        report.warnings.push("没有导入任何 share 卡片；请检查下方跳过原因。".to_string());
    }
    Ok(report)
}

async fn connect_import_base(state: &WebState, env_id: i64) -> anyhow::Result<(Environment, RouterClient, DeviceIdentity, String)> {
    let env = state
        .app
        .db(move |conn| store::get_environment(conn, env_id))
        .await?
        .ok_or_else(|| anyhow::anyhow!("环境不存在"))?;
    if env.router_url.trim().is_empty() || env.admin_email.trim().is_empty() {
        anyhow::bail!("环境缺少 Router 地址或管理员邮箱");
    }
    let identity = ensure_router_device(state, env_id).await?;
    let client = RouterClient::new(&env.router_url)?;
    let device_id = client.register_device(&identity).await?;
    let device_key = router_device_id_key(env_id);
    let stored_device_id = device_id.clone();
    state
        .app
        .db(move |conn| store::set_setting(conn, &device_key, &stored_device_id))
        .await?;
    Ok((env, client, identity, device_id))
}

async fn connect_and_import_with_password(state: &WebState, env_id: i64, password: &str) -> anyhow::Result<ImportReport> {
    let (env, client, identity, device_id) = connect_import_base(state, env_id).await?;
    let login = client
        .password_login(&identity, &device_id, &env.admin_email, password)
        .await?;
    // Persist before any later network step. Otherwise a partial import could
    // strand the operator without the rotating credential needed for recovery.
    store_router_refresh_token(state, env_id, &login.refresh_token).await?;
    import_with_access_token(state, &env, &login.access_token).await
}

async fn connect_and_import_with_refresh(state: &WebState, env_id: i64) -> anyhow::Result<ImportReport> {
    let (env, client, _identity, _device_id) = connect_import_base(state, env_id).await?;
    let key = router_refresh_token_key(env_id);
    let refresh_token = state
        .app
        .db(move |conn| store::get_setting(conn, &key))
        .await?
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("还没有可同步的 Router 会话；请先用管理员密码执行一次「保存并连接导入」"))?;
    let login = client.refresh_session(&refresh_token).await?;
    // Refresh tokens rotate on every use. Save the replacement before doing
    // anything else; the old token has already been revoked by the Router.
    store_router_refresh_token(state, env_id, &login.refresh_token).await?;
    import_with_access_token(state, &env, &login.access_token).await
}

enum ImportAuth<'a> {
    Password(&'a str),
    Refresh,
}

fn import_report_page(env_id: i64, environment_name: String, report: ImportReport) -> Result<Response, WebError> {
    Ok(render(&EnvironmentImportPage {
        nav: "providers",
        asset_version: ASSET_VERSION,
        toast: String::new(),
        environment_id: env_id,
        environment_name,
        report,
    })?.into_response())
}

async fn import_result_response(
    state: &WebState,
    ip: ClientIp,
    env_id: i64,
    slug: &str,
    auth: ImportAuth<'_>,
) -> Result<Response, WebError> {
    let result = match auth {
        ImportAuth::Password(password) => connect_and_import_with_password(state, env_id, password).await,
        ImportAuth::Refresh => connect_and_import_with_refresh(state, env_id).await,
    };
    match result {
        Ok(report) => {
            record_router_sync(state, env_id, "ok", &import_success_detail(&report)).await;
            audit(
                state,
                ip,
                "environment_router_imported",
                &format!(
                    "environment {} imported: {} cards new, {} updated, {} targets refreshed, {} skipped",
                    slug, report.cards_created, report.cards_updated, report.targets_refreshed, report.skipped.len()
                ),
            )
            .await;
            let env = load_environment(state, env_id).await?;
            import_report_page(env_id, env.name, report)
        }
        Err(err) => {
            record_router_sync(state, env_id, "error", "失败；详情见审计日志").await;
            audit(
                state,
                ip,
                "environment_router_import_failed",
                &format!("environment {} import failed: {:#}", slug, err),
            )
            .await;
            let env = load_environment(state, env_id).await?;
            let mut page = EnvironmentFormPage::from_env(&env);
            page.error = format!("环境已保存，但连接导入失败：{err:#}");
            Ok(render(&page)?.into_response())
        }
    }
}

pub(crate) async fn environment_create(
    State(state): State<WebState>,
    ip: ClientIp,
    Form(form): Form<EnvironmentForm>,
) -> Result<Response, WebError> {
    let slug = derive_environment_slug(&form);
    if let Err(msg) = validate_environment_form(&form, &slug) {
        let mut page = environment_page_from_form(&form, &slug, None);
        page.error = msg;
        return Ok(render(&page)?.into_response());
    }
    let now = util::now_millis();
    let mut env = environment_model(0, &form, &slug, 0);
    // Secrets are write-only on update, but creation takes the initial value.
    env.default_api_key = form.default_api_key.trim().to_string();
    env.read_token = form.read_token.trim().to_string();
    if checkbox(&form.default_api_key_clear) {
        env.default_api_key.clear();
    }
    if checkbox(&form.read_token_clear) {
        env.read_token.clear();
    }
    let result = state.app.db(move |conn| store::insert_environment(conn, &env, now)).await;
    match result {
        Ok(id) => {
            audit(&state, ip, "environment_created", &format!("environment {} created", slug)).await;
            if checkbox(&form.connect_import) {
                return import_result_response(&state, ip, id, &slug, ImportAuth::Password(&form.admin_password)).await;
            }
            Ok(saved_redirect(&format!("/admin/environments/{}", id)))
        }
        Err(e) if is_unique_violation(&e) => {
            let mut page = environment_page_from_form(&form, &slug, None);
            page.error = "这个 slug 已经被占用。".to_string();
            Ok(render(&page)?.into_response())
        }
        Err(e) => Err(WebError::internal(e)),
    }
}

async fn load_environment(state: &WebState, id: i64) -> Result<Environment, WebError> {
    state
        .app
        .db(move |conn| store::get_environment(conn, id))
        .await?
        .ok_or_else(|| WebError::not_found(format!("环境 #{} 不存在", id)))
}

pub(crate) async fn environment_edit(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    let env = load_environment(&state, id).await?;
    Ok(render(&EnvironmentFormPage::from_env(&env))?.into_response())
}

pub(crate) async fn environment_update(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
    Form(form): Form<EnvironmentForm>,
) -> Result<Response, WebError> {
    let existing = load_environment(&state, id).await?;
    // The slug input is disabled (absent from the POST body) when locked;
    // either way a locked slug always keeps the database value.
    let slug = if existing.public {
        existing.slug.clone()
    } else {
        derive_environment_slug(&form)
    };
    if let Err(msg) = validate_environment_form(&form, &slug) {
        let mut page = environment_page_from_form(&form, &slug, Some(&existing));
        page.error = msg;
        return Ok(render(&page)?.into_response());
    }
    let now = util::now_millis();
    let env = environment_model(id, &form, &slug, existing.revision);
    let api_key = KeyUpdate::from_form(&form.default_api_key, checkbox(&form.default_api_key_clear));
    let read_token = KeyUpdate::from_form(&form.read_token, checkbox(&form.read_token_clear));
    let slug_for_audit = slug.clone();
    let result = state
        .app
        .db(move |conn| store::update_environment(conn, &env, api_key, read_token, now))
        .await;
    match result {
        Ok(true) => {
            audit(&state, ip, "environment_updated", &format!("environment {} updated", slug_for_audit)).await;
            if checkbox(&form.connect_import) {
                return import_result_response(&state, ip, id, &slug_for_audit, ImportAuth::Password(&form.admin_password)).await;
            }
            if checkbox(&form.sync_import) {
                return import_result_response(&state, ip, id, &slug_for_audit, ImportAuth::Refresh).await;
            }
            Ok(saved_redirect(&format!("/admin/environments/{}", id)))
        }
        Ok(false) => Err(WebError::not_found("环境不存在")),
        Err(e) if is_unique_violation(&e) => {
            let mut page = environment_page_from_form(&form, &slug, Some(&existing));
            page.error = "这个 slug 已经被占用。".to_string();
            Ok(render(&page)?.into_response())
        }
        Err(e) => Err(WebError::internal(e)),
    }
}

pub(crate) async fn environment_sync_now(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let env = load_environment(&state, id).await?;
    let slug = env.slug.clone();
    match connect_and_import_with_refresh(&state, id).await {
        Ok(report) => {
            record_router_sync(&state, id, "ok", &import_success_detail(&report)).await;
            audit(
                &state,
                ip,
                "environment_router_imported",
                &format!(
                    "environment {} manually synced: {} cards new, {} updated, {} targets refreshed, {} skipped",
                    slug, report.cards_created, report.cards_updated, report.targets_refreshed, report.skipped.len()
                ),
            )
            .await;
            let env = load_environment(&state, id).await?;
            import_report_page(id, env.name, report)
        }
        Err(err) => {
            record_router_sync(&state, id, "error", "失败；详情见审计日志").await;
            audit(
                &state,
                ip,
                "environment_router_import_failed",
                &format!("environment {} manual sync failed: {:#}", slug, err),
            )
            .await;
            Ok(Redirect::to(&format!("/admin/providers?sync_failed={id}")).into_response())
        }
    }
}

pub(crate) async fn environment_delete(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let existing = load_environment(&state, id).await?;
    let deleted = state.app.db(move |conn| store::delete_environment(conn, id)).await?;
    if deleted {
        // Device keys are scoped by numeric environment id. Remove them so a
        // future rowid reuse can never inherit the old Router identity; this
        // cleanup is best-effort because the environment delete itself has
        // already committed.
        let secret_key = router_device_secret_key(id);
        let device_key = router_device_id_key(id);
        let refresh_key = router_refresh_token_key(id);
        let sync_at_key = router_last_sync_at_key(id);
        let sync_status_key = router_last_sync_status_key(id);
        let sync_detail_key = router_last_sync_detail_key(id);
        let _ = state
            .app
            .db(move |conn| {
                store::delete_setting(conn, &secret_key)?;
                store::delete_setting(conn, &device_key)?;
                store::delete_setting(conn, &refresh_key)?;
                store::delete_setting(conn, &sync_at_key)?;
                store::delete_setting(conn, &sync_status_key)?;
                store::delete_setting(conn, &sync_detail_key)?;
                Ok(())
            })
            .await;
        audit(
            &state,
            ip,
            "environment_deleted",
            &format!("environment {} ({}) deleted with its targets and results", existing.name, existing.slug),
        )
        .await;
    }
    Ok(Redirect::to("/admin/providers").into_response())
}

// ===========================================================================
// Share cards: picking which imported Router share a provider tests against.
// ===========================================================================

pub(crate) async fn share_card_select(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let card = state
        .app
        .db(move |conn| store::get_share_card(conn, id))
        .await?
        .ok_or_else(|| WebError::not_found("share 卡片不存在（可能已被同步清理）"))?;
    if !card.present {
        return Err(WebError::bad_request(format!(
            "share {} 已不在 Router 的可调用列表里，不能选择；请重新同步或改选其他卡片",
            card.share_id
        )));
    }
    let card_id = card.id;
    let share_label = format!("{} ({})", card.share_name, card.share_id);
    let provider_key = state
        .app
        .db(move |conn| {
            let (provider, _target_id, _created) =
                router_import::select_share_card(conn, &card, util::now_millis())?;
            Ok(provider.key)
        })
        .await?;
    audit(
        &state,
        ip,
        "share_card_selected",
        &format!(
            "share card {} selected for provider {}: {}",
            card_id, provider_key, share_label
        ),
    )
    .await;
    Ok(saved_redirect(&format!("/admin/providers?provider={provider_key}")).into_response())
}

// ===========================================================================
// Agents
// ===========================================================================

#[derive(Template)]
#[template(path = "web/agents.html")]
struct AgentsPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    machines: Vec<MachineRow>,
    agents: Vec<AgentRow>,
}

struct MachineRow {
    id: i64,
    ip: String,
    status: String,
    last_scan_text: String,
    agent_count: i64,
}

struct AgentRow {
    id: i64,
    name: String,
    key: String,
    protocol_label: &'static str,
    version: String,
    enabled: bool,
    public: bool,
    use_tap: bool,
    machine_ip: String,
    binary_path: String,
}

pub(crate) async fn agents_list(
    State(state): State<WebState>,
    Query(flash): Query<FlashQuery>,
) -> Result<Response, WebError> {
    let (agents, machines, pairs) = state
        .app
        .db(|conn| {
            Ok((
                store::list_agents(conn)?,
                store::list_machines(conn)?,
                store::agent_machine_pairs(conn)?,
            ))
        })
        .await?;
    let machine_by_id: std::collections::HashMap<i64, &Machine> =
        machines.iter().map(|m| (m.id, m)).collect();
    let machine_by_agent: std::collections::HashMap<i64, i64> = pairs.into_iter().collect();
    let page = AgentsPage {
        nav: "agents",
        asset_version: ASSET_VERSION,
        toast: flash.toast("已保存"),
        machines: machines
            .iter()
            .map(|m| MachineRow {
                id: m.id,
                ip: m.ip.clone(),
                status: m.status.clone(),
                last_scan_text: m
                    .last_scan_at
                    .map(|ts| util::format_time(ts, 480))
                    .unwrap_or_else(|| "未扫描".to_string()),
                agent_count: machine_by_agent
                    .values()
                    .filter(|machine_id| **machine_id == m.id)
                    .count() as i64,
            })
            .collect(),
        agents: agents
            .into_iter()
            .map(|a| {
                let machine_ip = machine_by_agent
                    .get(&a.id)
                    .and_then(|id| machine_by_id.get(id))
                    .map(|m| m.ip.clone())
                    .unwrap_or_default();
                AgentRow {
                    id: a.id,
                    name: a.name,
                    key: a.key,
                    protocol_label: a.protocol.label(),
                    version: a.last_version,
                    enabled: a.enabled,
                    public: a.public,
                    use_tap: a.use_tap,
                    machine_ip,
                    binary_path: a.binary_path,
                }
            })
            .collect(),
    };
    Ok(render(&page)?.into_response())
}


#[derive(Debug, Deserialize)]
pub(crate) struct MachineForm {
    ip: String,
}

/// Register a machine by IP and immediately scan the `/data/<cli>/bin`
/// installation convention over passwordless SSH.
pub(crate) async fn machine_create(
    State(state): State<WebState>,
    ip: ClientIp,
    Form(form): Form<MachineForm>,
) -> Result<Response, WebError> {
    let ip_text = form.ip.trim().to_string();
    if ip_text.parse::<std::net::IpAddr>().is_err() {
        return Err(WebError::bad_request("执行机器只填写 IP 地址，例如 10.0.0.8。"));
    }
    let now = util::now_millis();
    let machine_id = state
        .app
        .db({
            let ip_text = ip_text.clone();
            move |conn| store::upsert_machine(conn, &ip_text, now)
        })
        .await?;
    let machine = state
        .app
        .db(move |conn| store::get_machine(conn, machine_id))
        .await?
        .ok_or_else(|| WebError::internal(anyhow::anyhow!("machine disappeared after upsert")))?;

    match crate::machines::scan_machine(&machine).await {
        Ok(report) => {
            let scan_json = serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_string());
            let count = report.agents.len();
            let applied = state
                .app
                .db(move |conn| {
                    store::update_machine_scan(conn, machine_id, "ok", &scan_json, now)?;
                    crate::machines::apply_scan_to_agents(conn, machine_id, &report, now)
                })
                .await?;
            audit(
                &state,
                ip,
                "machine_scanned",
                &format!("machine {} scanned; {} agents discovered, {} applied", machine.ip, count, applied),
            )
            .await;
            Ok(saved_redirect("/admin/agents"))
        }
        Err(error) => {
            let message = error.to_string();
            let scan_json = serde_json::json!({"error": message}).to_string();
            state
                .app
                .db(move |conn| store::update_machine_scan(conn, machine_id, "error", &scan_json, now))
                .await?;
            audit(&state, ip, "machine_scan_failed", &format!("machine {} scan failed", machine.ip)).await;
            Err(WebError::bad_request(format!(
                "机器 {} 已保存，但 SSH 扫描失败：{}。请确认 root 密钥免密和 /data/<cli>/bin 安装约定。",
                machine.ip, message
            )))
        }
    }
}

pub(crate) async fn machine_delete(
    State(state): State<WebState>,
    ip: ClientIp,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    let deleted = state.app.db(move |conn| store::delete_machine(conn, id)).await?;
    if deleted {
        audit(&state, ip, "machine_deleted", &format!("machine #{} deleted", id)).await;
    }
    Ok(Redirect::to("/admin/agents").into_response())
}

#[derive(Template)]
#[template(path = "web/agent_form.html")]
struct AgentFormPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    is_new: bool,
    error: String,
    form_action: String,
    name: String,
    key: String,
    key_locked: bool,
    client_family: String,
    router_agent_key: String,
    protocol: String,
    output_format: String,
    timeout_secs: i64,
    sort_order: i64,
    enabled: bool,
    use_tap: bool,
    public: bool,
    binary_path: String,
    version_args: String,
    last_version: String,
    last_sha: String,
    args_template: String,
    continue_template: String,
    env_template: String,
    files_template: String,
    notes: String,
}

impl AgentFormPage {
    fn blank() -> Self {
        AgentFormPage {
            nav: "agents",
            asset_version: ASSET_VERSION,
            toast: String::new(),
            is_new: true,
            error: String::new(),
            form_action: "/admin/agents/new".to_string(),
            name: String::new(),
            key: String::new(),
            key_locked: false,
            client_family: String::new(),
            router_agent_key: String::new(),
            protocol: Protocol::Messages.as_str().to_string(),
            output_format: OutputFormat::ClaudeStreamJson.as_str().to_string(),
            timeout_secs: 180,
            sort_order: 0,
            enabled: true,
            use_tap: true,
            public: true,
            binary_path: String::new(),
            version_args: "--version".to_string(),
            last_version: String::new(),
            last_sha: String::new(),
            args_template: String::new(),
            continue_template: String::new(),
            env_template: String::new(),
            files_template: String::new(),
            notes: String::new(),
        }
    }

    fn from_agent(agent: &Agent) -> Self {
        let mut page = AgentFormPage::blank();
        page.is_new = false;
        page.form_action = format!("/admin/agents/{}", agent.id);
        page.name = agent.name.clone();
        page.key = agent.key.clone();
        page.key_locked = agent.public;
        page.client_family = agent.client_family.clone();
        page.router_agent_key = agent.router_agent_key.clone();
        page.protocol = agent.protocol.as_str().to_string();
        page.output_format = agent.output_format.as_str().to_string();
        page.timeout_secs = agent.timeout_secs;
        page.sort_order = agent.sort_order;
        page.enabled = agent.enabled;
        page.use_tap = agent.use_tap;
        page.public = agent.public;
        page.binary_path = agent.binary_path.clone();
        page.version_args = agent.version_args.clone();
        page.last_version = agent.last_version.clone();
        page.last_sha = agent
            .last_binary_sha256
            .chars()
            .take(8)
            .collect::<String>();
        page.args_template = agent.args_template.clone();
        page.continue_template = agent.continue_template.clone();
        page.env_template = agent.env_template.clone();
        page.files_template = agent.files_template.clone();
        page.notes = agent.notes.clone();
        page
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct AgentForm {
    name: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    client_family: String,
    #[serde(default)]
    router_agent_key: String,
    #[serde(default)]
    protocol: String,
    #[serde(default)]
    output_format: String,
    #[serde(default)]
    timeout_secs: i64,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    enabled: Option<String>,
    #[serde(default)]
    use_tap: Option<String>,
    #[serde(default)]
    public: Option<String>,
    #[serde(default)]
    binary_path: String,
    #[serde(default)]
    version_args: String,
    #[serde(default)]
    args_template: String,
    #[serde(default)]
    continue_template: String,
    #[serde(default)]
    env_template: String,
    #[serde(default)]
    files_template: String,
    #[serde(default)]
    notes: String,
}

fn validate_agent_form(form: &AgentForm, key: &str) -> Result<(), String> {
    if form.name.trim().is_empty() {
        return Err("名称不能为空。".to_string());
    }
    if !valid_key(key) {
        return Err("行标识只能用小写字母、数字和连字符，最长 64。".to_string());
    }
    if form.client_family.trim().is_empty() {
        return Err("客户端族不能为空——合同和 Router 日志靠它对账。".to_string());
    }
    if Protocol::parse(&form.protocol).is_none() {
        return Err("协议不是合法的四种之一。".to_string());
    }
    if OutputFormat::parse(&form.output_format).is_none() {
        return Err("输出格式不合法。".to_string());
    }
    if !form.binary_path.trim().starts_with('/') {
        return Err("二进制路径必须是绝对路径（§12 命令执行约束）。".to_string());
    }
    if form.args_template.trim().is_empty() {
        return Err("参数模板不能为空。".to_string());
    }
    if !(10..=3600).contains(&form.timeout_secs) {
        return Err("超时要在 10 到 3600 秒之间。".to_string());
    }
    Ok(())
}

fn agent_model(id: i64, form: &AgentForm, key: &str) -> Agent {
    Agent {
        id,
        key: key.to_string(),
        name: form.name.trim().to_string(),
        client_family: form.client_family.trim().to_string(),
        router_agent_key: form.router_agent_key.trim().to_string(),
        protocol: Protocol::parse(&form.protocol).unwrap_or(Protocol::Messages),
        preset_key: None,
        binary_path: form.binary_path.trim().to_string(),
        version_args: form.version_args.trim().to_string(),
        args_template: form.args_template.clone(),
        continue_template: form.continue_template.clone(),
        env_template: form.env_template.clone(),
        files_template: form.files_template.clone(),
        output_format: OutputFormat::parse(&form.output_format).unwrap_or(OutputFormat::PlainText),
        timeout_secs: form.timeout_secs,
        use_tap: checkbox(&form.use_tap),
        enabled: checkbox(&form.enabled),
        public: checkbox(&form.public),
        sort_order: form.sort_order,
        notes: form.notes.clone(),
        last_version: String::new(),
        last_binary_sha256: String::new(),
        version_checked_at: None,
    }
}

pub(crate) async fn agent_new(State(_state): State<WebState>) -> Result<Response, WebError> {
    Ok(render(&AgentFormPage::blank())?.into_response())
}

pub(crate) async fn agent_create(
    State(state): State<WebState>,
    ip: ClientIp,
    Form(form): Form<AgentForm>,
) -> Result<Response, WebError> {
    let key = form.key.trim().to_string();
    if let Err(msg) = validate_agent_form(&form, &key) {
        let mut page = AgentFormPage::blank();
        page.error = msg;
        page.name = form.name.clone();
        page.key = key.clone();
        return Ok(render(&page)?.into_response());
    }
    let now = util::now_millis();
    let agent = agent_model(0, &form, &key);
    let result = state.app.db(move |conn| store::insert_agent(conn, &agent, now)).await;
    match result {
        Ok(id) => {
            audit(&state, ip, "agent_created", &format!("agent {} created", key)).await;
            Ok(saved_redirect(&format!("/admin/agents/{}", id)))
        }
        Err(e) if is_unique_violation(&e) => {
            let mut page = AgentFormPage::blank();
            page.error = "这个行标识已经被占用。".to_string();
            page.name = form.name.clone();
            page.key = key;
            Ok(render(&page)?.into_response())
        }
        Err(e) => Err(WebError::internal(e)),
    }
}

async fn load_agent(state: &WebState, id: i64) -> Result<Agent, WebError> {
    state
        .app
        .db(move |conn| store::get_agent(conn, id))
        .await?
        .ok_or_else(|| WebError::not_found(format!("Agent #{} 不存在", id)))
}

pub(crate) async fn agent_edit(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    let agent = load_agent(&state, id).await?;
    Ok(render(&AgentFormPage::from_agent(&agent))?.into_response())
}

pub(crate) async fn agent_update(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
    Form(form): Form<AgentForm>,
) -> Result<Response, WebError> {
    let existing = load_agent(&state, id).await?;
    let key = if existing.public {
        existing.key.clone()
    } else {
        form.key.trim().to_string()
    };
    if let Err(msg) = validate_agent_form(&form, &key) {
        let mut page = AgentFormPage::from_agent(&existing);
        page.error = msg;
        return Ok(render(&page)?.into_response());
    }
    let now = util::now_millis();
    let mut agent = agent_model(id, &form, &key);
    // Version-detect fields are owned by the detection job, not the form.
    agent.preset_key = existing.preset_key.clone();
    agent.last_version = existing.last_version.clone();
    agent.last_binary_sha256 = existing.last_binary_sha256.clone();
    agent.version_checked_at = existing.version_checked_at;
    let key_for_audit = key.clone();
    let result = state.app.db(move |conn| store::update_agent(conn, &agent, now)).await;
    match result {
        Ok(true) => {
            audit(&state, ip, "agent_updated", &format!("agent {} updated", key_for_audit)).await;
            Ok(saved_redirect(&format!("/admin/agents/{}", id)))
        }
        Ok(false) => Err(WebError::not_found("Agent 不存在")),
        Err(e) if is_unique_violation(&e) => {
            let mut page = AgentFormPage::from_agent(&existing);
            page.error = "这个行标识已经被占用。".to_string();
            Ok(render(&page)?.into_response())
        }
        Err(e) => Err(WebError::internal(e)),
    }
}

pub(crate) async fn agent_delete(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let existing = load_agent(&state, id).await?;
    let deleted = state.app.db(move |conn| store::delete_agent(conn, id)).await?;
    if deleted {
        audit(&state, ip, "agent_deleted", &format!("agent {} deleted with its results", existing.key)).await;
    }
    Ok(Redirect::to("/admin/agents").into_response())
}

pub(crate) async fn agent_toggle_enabled(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let existing = load_agent(&state, id).await?;
    let mut agent = existing.clone();
    agent.enabled = !agent.enabled;
    let now = util::now_millis();
    let flipped = agent.enabled;
    let key = agent.key.clone();
    state
        .app
        .db(move |conn| store::update_agent(conn, &agent, now))
        .await?;
    audit(
        &state,
        ip,
        "agent_updated",
        &format!("agent {} {}", key, if flipped { "enabled" } else { "disabled" }),
    )
    .await;
    Ok(Redirect::to("/admin/agents").into_response())
}

// ===========================================================================
// Providers
// ===========================================================================

#[derive(Template)]
#[template(path = "web/providers.html")]
struct ProvidersPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    sync_failed: bool,
    can_create_target: bool,
    routers: Vec<RouterRow>,
    tabs: Vec<ProviderTab>,
    panel: Option<ProviderPanel>,
}

struct RouterRow {
    id: i64,
    name: String,
    slug: String,
    router_url: String,
    admin_email: String,
    device_label: String,
    can_sync: bool,
    session_label: &'static str,
    session_class: &'static str,
    target_count: i64,
    provider_count: i64,
    card_count: i64,
    last_sync_class: &'static str,
    last_sync_label: &'static str,
    last_sync_text: String,
    last_sync_detail: String,
}

struct ProviderTab {
    key: String,
    name: String,
    logo_html: String,
    card_count: i64,
    active: bool,
    enabled: bool,
    url: String,
}

struct ProviderPanel {
    id: i64,
    key: String,
    name: String,
    name_en: String,
    provider_type: String,
    enabled: bool,
    public: bool,
    logo_html: String,
    sections: Vec<ProviderEnvSection>,
}

struct ProviderEnvSection {
    env_label: String,
    target: Option<TargetStrip>,
    cards: Vec<ShareCardRow>,
}

struct TargetStrip {
    target_id: i64,
    state_class: &'static str,
    state_label: &'static str,
    share_label: String,
    base_url: String,
    manual: bool,
    gone: bool,
    detail: String,
}

struct ShareCardRow {
    id: i64,
    selected: bool,
    ghost: bool,
    online: bool,
    dot_class: &'static str,
    status_hint: String,
    share_name: String,
    share_id: String,
    description: String,
    logo_html: String,
    access_label: String,
    access_class: &'static str,
    env_label: String,
    model_lines: Vec<String>,
    usage_text: String,
    usage_percent: i64,
    parallel_text: String,
    expiry_text: String,
    last_seen_text: String,
    select_label: &'static str,
    select_confirm: String,
    select_disabled: bool,
}

/// Compact token counters: 1234 -> "1.2k", 98_000_000 -> "98M".
fn compact_tokens(value: i64) -> String {
    let abs = value.abs();
    if abs >= 1_000_000 {
        let v = value as f64 / 1_000_000.0;
        if v >= 100.0 {
            format!("{v:.0}M")
        } else {
            format!("{v:.1}M")
        }
    } else if abs >= 10_000 {
        format!("{:.0}k", value as f64 / 1000.0)
    } else if abs >= 1000 {
        format!("{:.1}k", value as f64 / 1000.0)
    } else {
        value.to_string()
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Sanitize a CSS color coming over the wire; anything exotic is dropped.
fn sanitize_color(color: &str) -> &str {
    let color = color.trim();
    if !color.is_empty()
        && color.len() <= 40
        && color
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'#' | b'(' | b')' | b',' | b'.' | b'%' | b' '))
    {
        color
    } else {
        ""
    }
}

/// Very dark brand colors (OpenAI's #111827, say) vanish on the dark theme.
/// When the catalog color is nearly black, drop it and let the glyph inherit
/// the surrounding text color instead — light mode looks identical either way.
fn color_nearly_black(color: &str) -> bool {
    let hex = color.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return false;
    }
    let Ok(r) = u8::from_str_radix(&hex[0..2], 16) else { return false };
    let Ok(g) = u8::from_str_radix(&hex[2..4], 16) else { return false };
    let Ok(b) = u8::from_str_radix(&hex[4..6], 16) else { return false };
    (r as u32 + g as u32 + b as u32) < 140
}

/// Pre-rendered provider logo markup for templates (`|safe`). Inline catalog
/// SVGs are frozen audited assets mirrored from the Router; fallback is an
/// escaped initials tile.
fn logo_html(icon_key: &str, icon_color: &str, fallback_name: &str, size: u32) -> String {
    if let Some(entry) = crate::provider_icons::icon_entry(icon_key) {
        if entry.inline {
            let wire_color = sanitize_color(icon_color);
            let color = if !wire_color.is_empty() {
                wire_color
            } else if entry.default_color != "currentColor" && !color_nearly_black(entry.default_color) {
                entry.default_color
            } else {
                ""
            };
            let color_style = if color.is_empty() {
                String::new()
            } else {
                format!("color:{color};")
            };
            return format!(
                "<span class=\"plogo\" style=\"width:{size}px;height:{size}px;font-size:{size}px;{color_style}\">{}</span>",
                entry.content
            );
        }
        return format!(
            "<img class=\"plogo\" src=\"{}\" width=\"{size}\" height=\"{size}\" alt=\"\" loading=\"lazy\">",
            entry.content
        );
    }
    let initials = crate::provider_icons::initials(fallback_name);
    format!(
        "<span class=\"plogo plogo-fallback\" style=\"width:{size}px;height:{size}px;font-size:{}px\">{}</span>",
        (size / 2).max(9),
        escape_html(&initials)
    )
}

/// Resolve the best catalog icon key for a provider row: explicit icon field
/// first, then the family mapping.
fn provider_icon_key(provider: &Provider) -> String {
    if !provider.icon.trim().is_empty()
        && crate::provider_icons::icon_entry(provider.icon.trim()).is_some()
    {
        return provider.icon.trim().to_string();
    }
    if let Some(icon) = crate::provider_icons::family_icon(&provider.family_id) {
        return icon.to_string();
    }
    provider.icon.trim().to_string()
}

fn access_badge(access: &str) -> (String, &'static str) {
    match access.trim().to_ascii_lowercase().as_str() {
        "owner" => ("自有".to_string(), "st-pass"),
        "shared" | "shareto" => ("共享".to_string(), "st-running"),
        "free" => ("免费".to_string(), "st-partial"),
        "catalog" => ("市场".to_string(), "st-muted"),
        _ => (String::new(), "st-muted"),
    }
}

fn expiry_label(expires_at: &str) -> String {
    let trimmed = expires_at.trim();
    if trimmed.is_empty() {
        return "—".to_string();
    }
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        if chrono::Datelike::year(&at) >= 2099 {
            return "长期".to_string();
        }
        return at.format("%Y-%m-%d").to_string();
    }
    util::truncate_chars(trimmed, 10)
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProvidersQuery {
    provider: Option<String>,
    saved: Option<String>,
    sync_failed: Option<i64>,
}

pub(crate) async fn providers_list(
    State(state): State<WebState>,
    Query(query): Query<ProvidersQuery>,
) -> Result<Response, WebError> {
    let requested_tab = query.provider.clone().unwrap_or_default();
    let data = state
        .app
        .db(move |conn| {
            let now = util::now_millis();
            let envs = store::list_environments(conn)?;
            let all_providers = store::list_providers(conn)?;
            let targets = store::list_targets(conn)?;
            let cards = store::list_share_cards(conn)?;

            let mut routers = Vec::new();
            for env in &envs {
                let target_count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM targets WHERE environment_id = ?1",
                    [env.id],
                    |row| row.get(0),
                )?;
                let provider_count: i64 = conn.query_row(
                    "SELECT COUNT(DISTINCT provider_id) FROM targets WHERE environment_id = ?1",
                    [env.id],
                    |row| row.get(0),
                )?;
                let card_count = cards
                    .iter()
                    .filter(|card| card.environment_id == env.id && card.present)
                    .count() as i64;
                let device_id = store::get_setting(conn, &router_device_id_key(env.id))?.unwrap_or_default();
                let has_refresh = store::get_setting(conn, &router_refresh_token_key(env.id))?
                    .map(|token| !token.trim().is_empty())
                    .unwrap_or(false);
                let last_sync_at = store::get_setting(conn, &router_last_sync_at_key(env.id))?
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(0);
                let last_status = store::get_setting(conn, &router_last_sync_status_key(env.id))?.unwrap_or_default();
                let last_detail = store::get_setting(conn, &router_last_sync_detail_key(env.id))?.unwrap_or_default();
                let (last_sync_class, last_sync_label) = match last_status.as_str() {
                    "ok" => ("st-pass", "成功"),
                    "error" => ("st-fail", "失败"),
                    _ => ("st-muted", "未同步"),
                };
                routers.push(RouterRow {
                    id: env.id,
                    name: env.name.clone(),
                    slug: env.slug.clone(),
                    router_url: env.router_url.clone(),
                    admin_email: env.admin_email.clone(),
                    device_label: if device_id.is_empty() { "未注册".to_string() } else { device_id },
                    can_sync: has_refresh,
                    session_label: if has_refresh { "可免密码同步" } else { "需密码重连" },
                    session_class: if has_refresh { "st-pass" } else { "st-partial" },
                    target_count,
                    provider_count,
                    card_count,
                    last_sync_class,
                    last_sync_label,
                    last_sync_text: if last_sync_at > 0 { rel_time(last_sync_at, now) } else { "—".to_string() },
                    last_sync_detail: last_detail,
                });
            }
            Ok((now, envs, all_providers, targets, cards, routers))
        })
        .await?;
    let (now, envs, all_providers, targets, cards, routers) = data;

    let cards_for = |provider: &Provider| -> Vec<&crate::models::ShareCard> {
        cards.iter()
            .filter(|card| card.provider_type.eq_ignore_ascii_case(&provider.provider_type))
            .collect()
    };

    // Tabs: every provider, in matrix order. The active tab is the requested
    // one, else the first provider that actually has cards, else the first.
    let mut providers_sorted = all_providers.clone();
    providers_sorted.sort_by(|a, b| a.sort_order.cmp(&b.sort_order).then_with(|| a.key.cmp(&b.key)));
    let active_key = if !requested_tab.is_empty()
        && providers_sorted.iter().any(|p| p.key == requested_tab)
    {
        requested_tab.clone()
    } else {
        providers_sorted
            .iter()
            .find(|p| !cards_for(p).is_empty())
            .or_else(|| providers_sorted.first())
            .map(|p| p.key.clone())
            .unwrap_or_default()
    };

    let tabs: Vec<ProviderTab> = providers_sorted
        .iter()
        .map(|provider| {
            let icon_key = provider_icon_key(provider);
            ProviderTab {
                key: provider.key.clone(),
                name: provider.name.clone(),
                logo_html: logo_html(&icon_key, "", &provider.name, 18),
                card_count: cards_for(provider).len() as i64,
                active: provider.key == active_key,
                enabled: provider.enabled,
                url: format!("/admin/providers?provider={}", provider.key),
            }
        })
        .collect();

    let multi_env = envs.len() > 1;
    let panel = providers_sorted
        .iter()
        .find(|provider| provider.key == active_key)
        .map(|provider| {
            let icon_key = provider_icon_key(provider);
            let provider_cards = cards_for(provider);
            let mut sections = Vec::new();
            for env in &envs {
                let env_cards: Vec<&crate::models::ShareCard> = provider_cards
                    .iter()
                    .filter(|card| card.environment_id == env.id)
                    .copied()
                    .collect();
                let target = targets
                    .iter()
                    .find(|target| target.provider_id == provider.id && target.environment_id == env.id);
                if env_cards.is_empty() && target.is_none() {
                    continue;
                }

                let strip = target.map(|target| {
                    let matching_card = env_cards
                        .iter()
                        .find(|card| card.share_id == target.share_id);
                    let auto = target.notes.contains(router_import::AUTO_IMPORT_MARKER);
                    let (state_class, state_label, manual, gone) = match matching_card {
                        Some(card) if card.present => ("st-pass", "测试中", false, false),
                        Some(_) => ("st-fail", "已从 Router 消失", false, true),
                        None if auto => ("st-partial", "已选但未同步", false, false),
                        None => ("st-muted", "手工目标", true, false),
                    };
                    let share_label = matching_card
                        .map(|card| card.share_name.clone())
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| {
                            if target.share_id.trim().is_empty() {
                                "未绑定 Share".to_string()
                            } else {
                                target.share_id.clone()
                            }
                        });
                    let detail = match (manual, gone) {
                        (true, _) => "手工维护；选择下方卡片会覆盖此配置".to_string(),
                        (_, true) => "该 Share 已不在 Router 可调用列表；矩阵列会持续失败，请改选其他卡片".to_string(),
                        _ if matching_card.is_none() => "目标指向的 Share 未出现在卡片里；重新同步或改选".to_string(),
                        _ => String::new(),
                    };
                    TargetStrip {
                        target_id: target.id,
                        state_class,
                        state_label,
                        share_label,
                        base_url: target.effective_base_url(env),
                        manual,
                        gone,
                        detail,
                    }
                });

                let mut rows: Vec<ShareCardRow> = env_cards
                    .iter()
                    .map(|card| {
                        let selected = target
                            .map(|target| target.share_id == card.share_id)
                            .unwrap_or(false);
                        let overwrites = target
                            .map(|target| target.share_id != card.share_id)
                            .unwrap_or(false);
                        let overwrite_manual = target
                            .map(|target| {
                                target.share_id != card.share_id
                                    && !target.notes.contains(router_import::AUTO_IMPORT_MARKER)
                                    && env_cards.iter().all(|other| other.share_id != target.share_id)
                            })
                            .unwrap_or(false);
                        let select_confirm = if !overwrites {
                            String::new()
                        } else if overwrite_manual {
                            format!(
                                "当前是手工目标配置。选择「{}」会覆盖它（自定义 Key 和频率会保留）。确定用于测试？",
                                card.share_name
                            )
                        } else {
                            format!(
                                "将 {} 的测试 Share 切换为「{}」。确定？",
                                provider.name, card.share_name
                            )
                        };
                        let (access_label, access_class) = access_badge(&card.access);
                        let model_lines = card
                            .protocols
                            .iter()
                            .map(|protocol| {
                                let model = card.model_for(*protocol);
                                format!(
                                    "{} · {}",
                                    protocol.short(),
                                    if model.trim().is_empty() { "缺模型" } else { model }
                                )
                            })
                            .collect::<Vec<_>>();
                        let unlimited_tokens = card.token_limit < 0;
                        let usage_percent = if !unlimited_tokens && card.token_limit > 0 {
                            ((card.tokens_used as f64 / card.token_limit as f64) * 100.0)
                                .round() as i64
                        } else {
                            -1
                        };
                        let usage_text = format!(
                            "{} / {}",
                            compact_tokens(card.tokens_used),
                            if unlimited_tokens { "∞".to_string() } else { compact_tokens(card.token_limit) }
                        );
                        let parallel_text = format!(
                            "{}/{}",
                            card.active_requests,
                            if card.parallel_limit < 0 { "∞".to_string() } else { card.parallel_limit.to_string() }
                        );
                        let (dot_class, status_hint) = if !card.present {
                            ("dot-error", "已从 Router 消失".to_string())
                        } else if card.is_online {
                            ("dot-pass", "在线".to_string())
                        } else {
                            ("dot-partial", "离线".to_string())
                        };
                        ShareCardRow {
                            id: card.id,
                            selected,
                            ghost: !card.present,
                            online: card.is_online,
                            dot_class,
                            status_hint,
                            share_name: if card.share_name.trim().is_empty() {
                                card.share_id.clone()
                            } else {
                                card.share_name.clone()
                            },
                            share_id: card.share_id.clone(),
                            description: card.description.clone(),
                            logo_html: logo_html(
                                if card.icon.is_empty() { &icon_key } else { &card.icon },
                                &card.icon_color,
                                &card.share_name,
                                20,
                            ),
                            access_label,
                            access_class,
                            env_label: if multi_env { env.name.clone() } else { String::new() },
                            model_lines,
                            usage_text,
                            usage_percent,
                            parallel_text,
                            expiry_text: expiry_label(&card.expires_at),
                            last_seen_text: rel_time(card.last_seen_at, now),
                            select_label: if selected { "✓ 测试中" } else { "用于测试" },
                            select_confirm,
                            select_disabled: selected || !card.present,
                        }
                    })
                    .collect();
                // Present cards first, then ghosts; selected always on top.
                rows.sort_by(|a, b| {
                    b.selected
                        .cmp(&a.selected)
                        .then_with(|| a.ghost.cmp(&b.ghost))
                        .then_with(|| b.online.cmp(&a.online))
                        .then_with(|| a.share_name.cmp(&b.share_name))
                });
                sections.push(ProviderEnvSection {
                    env_label: if multi_env { env.name.clone() } else { String::new() },
                    target: strip,
                    cards: rows,
                });
            }
            ProviderPanel {
                id: provider.id,
                key: provider.key.clone(),
                name: provider.name.clone(),
                name_en: provider.name_en.clone(),
                provider_type: provider.provider_type.clone(),
                enabled: provider.enabled,
                public: provider.public,
                logo_html: logo_html(&icon_key, "", &provider.name, 22),
                sections,
            }
        });

    let page = ProvidersPage {
        nav: "providers",
        asset_version: ASSET_VERSION,
        toast: if query.saved.is_some() { "已保存".to_string() } else { String::new() },
        sync_failed: query.sync_failed.is_some(),
        can_create_target: !envs.is_empty() && !all_providers.is_empty(),
        routers,
        tabs,
        panel,
    };
    Ok(render(&page)?.into_response())
}

#[derive(Template)]
#[template(path = "web/provider_form.html")]
struct ProviderFormPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    is_new: bool,
    error: String,
    form_action: String,
    name: String,
    name_en: String,
    key: String,
    key_locked: bool,
    icon: String,
    provider_type: String,
    family_id: String,
    sort_order: i64,
    enabled: bool,
    public: bool,
    notes: String,
}

impl ProviderFormPage {
    fn blank() -> Self {
        ProviderFormPage {
            nav: "providers",
            asset_version: ASSET_VERSION,
            toast: String::new(),
            is_new: true,
            error: String::new(),
            form_action: "/admin/providers/new".to_string(),
            name: String::new(),
            name_en: String::new(),
            key: String::new(),
            key_locked: false,
            icon: String::new(),
            provider_type: String::new(),
            family_id: String::new(),
            sort_order: 0,
            enabled: true,
            public: true,
            notes: String::new(),
        }
    }

    fn from_provider(provider: &Provider) -> Self {
        let mut page = ProviderFormPage::blank();
        page.is_new = false;
        page.form_action = format!("/admin/providers/{}", provider.id);
        page.name = provider.name.clone();
        page.name_en = provider.name_en.clone();
        page.key = provider.key.clone();
        page.key_locked = provider.public;
        page.icon = provider.icon.clone();
        page.provider_type = provider.provider_type.clone();
        page.family_id = provider.family_id.clone();
        page.sort_order = provider.sort_order;
        page.enabled = provider.enabled;
        page.public = provider.public;
        page.notes = provider.notes.clone();
        page
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProviderForm {
    name: String,
    #[serde(default)]
    name_en: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    icon: String,
    #[serde(default)]
    provider_type: String,
    #[serde(default)]
    family_id: String,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    enabled: Option<String>,
    #[serde(default)]
    public: Option<String>,
    #[serde(default)]
    notes: String,
}

fn validate_provider_form(form: &ProviderForm, key: &str) -> Result<(), String> {
    if form.name.trim().is_empty() {
        return Err("名称不能为空。".to_string());
    }
    if !valid_key(key) {
        return Err("标识只能用小写字母、数字和连字符，最长 64。".to_string());
    }
    if form.provider_type.trim().is_empty() {
        return Err("providerType 不能为空——合同对照靠它。".to_string());
    }
    if form.family_id.trim().is_empty() {
        return Err("familyId 不能为空。".to_string());
    }
    Ok(())
}

fn provider_model(id: i64, form: &ProviderForm, key: &str) -> Provider {
    Provider {
        id,
        key: key.to_string(),
        name: form.name.trim().to_string(),
        name_en: form.name_en.trim().to_string(),
        provider_type: form.provider_type.trim().to_string(),
        family_id: form.family_id.trim().to_string(),
        icon: form.icon.trim().to_string(),
        enabled: checkbox(&form.enabled),
        public: checkbox(&form.public),
        sort_order: form.sort_order,
        notes: form.notes.clone(),
    }
}

pub(crate) async fn provider_new(State(_state): State<WebState>) -> Result<Response, WebError> {
    Ok(render(&ProviderFormPage::blank())?.into_response())
}

pub(crate) async fn provider_create(
    State(state): State<WebState>,
    ip: ClientIp,
    Form(form): Form<ProviderForm>,
) -> Result<Response, WebError> {
    let key = form.key.trim().to_string();
    if let Err(msg) = validate_provider_form(&form, &key) {
        let mut page = ProviderFormPage::blank();
        page.error = msg;
        page.name = form.name.clone();
        page.key = key.clone();
        return Ok(render(&page)?.into_response());
    }
    let now = util::now_millis();
    let provider = provider_model(0, &form, &key);
    let result = state.app.db(move |conn| store::insert_provider(conn, &provider, now)).await;
    match result {
        Ok(id) => {
            audit(&state, ip, "provider_created", &format!("provider {} created", key)).await;
            Ok(saved_redirect(&format!("/admin/providers/{}", id)))
        }
        Err(e) if is_unique_violation(&e) => {
            let mut page = ProviderFormPage::blank();
            page.error = "这个标识已经被占用。".to_string();
            page.name = form.name.clone();
            page.key = key;
            Ok(render(&page)?.into_response())
        }
        Err(e) => Err(WebError::internal(e)),
    }
}

async fn load_provider(state: &WebState, id: i64) -> Result<Provider, WebError> {
    state
        .app
        .db(move |conn| store::get_provider(conn, id))
        .await?
        .ok_or_else(|| WebError::not_found(format!("供应商 #{} 不存在", id)))
}

pub(crate) async fn provider_edit(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    let provider = load_provider(&state, id).await?;
    Ok(render(&ProviderFormPage::from_provider(&provider))?.into_response())
}

pub(crate) async fn provider_update(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
    Form(form): Form<ProviderForm>,
) -> Result<Response, WebError> {
    let existing = load_provider(&state, id).await?;
    let key = if existing.public {
        existing.key.clone()
    } else {
        form.key.trim().to_string()
    };
    if let Err(msg) = validate_provider_form(&form, &key) {
        let mut page = ProviderFormPage::from_provider(&existing);
        page.error = msg;
        return Ok(render(&page)?.into_response());
    }
    let now = util::now_millis();
    let provider = provider_model(id, &form, &key);
    let key_for_audit = key.clone();
    let result = state.app.db(move |conn| store::update_provider(conn, &provider, now)).await;
    match result {
        Ok(true) => {
            audit(&state, ip, "provider_updated", &format!("provider {} updated", key_for_audit)).await;
            Ok(saved_redirect(&format!("/admin/providers/{}", id)))
        }
        Ok(false) => Err(WebError::not_found("供应商不存在")),
        Err(e) if is_unique_violation(&e) => {
            let mut page = ProviderFormPage::from_provider(&existing);
            page.error = "这个标识已经被占用。".to_string();
            Ok(render(&page)?.into_response())
        }
        Err(e) => Err(WebError::internal(e)),
    }
}

pub(crate) async fn provider_delete(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let existing = load_provider(&state, id).await?;
    let deleted = state.app.db(move |conn| store::delete_provider(conn, id)).await?;
    if deleted {
        audit(
            &state,
            ip,
            "provider_deleted",
            &format!("provider {} deleted with its targets and results", existing.key),
        )
        .await;
    }
    Ok(Redirect::to("/admin/providers").into_response())
}

pub(crate) async fn provider_toggle_enabled(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let existing = load_provider(&state, id).await?;
    let mut provider = existing.clone();
    provider.enabled = !provider.enabled;
    let now = util::now_millis();
    let flipped = provider.enabled;
    let key = provider.key.clone();
    state
        .app
        .db(move |conn| store::update_provider(conn, &provider, now))
        .await?;
    audit(
        &state,
        ip,
        "provider_updated",
        &format!("provider {} {}", key, if flipped { "enabled" } else { "disabled" }),
    )
    .await;
    Ok(Redirect::to("/admin/providers").into_response())
}

// ===========================================================================
// Targets
// ===========================================================================

#[derive(Debug, Deserialize)]
pub(crate) struct TargetsQuery {
    provider: Option<String>,
    saved: Option<String>,
}

pub(crate) async fn targets_list(Query(query): Query<TargetsQuery>) -> Response {
    match query.provider.as_deref().filter(|provider| !provider.is_empty()) {
        Some(provider) => {
            let encoded: String = url::form_urlencoded::byte_serialize(provider.as_bytes()).collect();
            Redirect::to(&format!("/admin/providers?provider={encoded}")).into_response()
        }
        None => Redirect::to("/admin/providers").into_response(),
    }
}

struct SelectOption {
    id: i64,
    name: String,
    slug: String,
    provider_type: String,
    current: bool,
}

#[derive(Template)]
#[template(path = "web/target_form.html")]
struct TargetFormPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    is_new: bool,
    error: String,
    form_action: String,
    provider_name: String,
    env_name: String,
    provider_options: Vec<SelectOption>,
    env_options: Vec<SelectOption>,
    pair_locked: bool,
    base_url: String,
    share_id: String,
    has_key: bool,
    key_tail: String,
    min_interval_secs: i64,
    p_messages: bool,
    p_responses: bool,
    p_chat: bool,
    p_generate_content: bool,
    model_messages: String,
    model_responses: String,
    model_chat: String,
    model_generate_content: String,
    notes: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TargetForm {
    #[serde(default)]
    provider_id: i64,
    #[serde(default)]
    environment_id: i64,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    share_id: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    api_key_clear: Option<String>,
    #[serde(default)]
    min_interval_secs: i64,
    #[serde(default)]
    p_messages: Option<String>,
    #[serde(default)]
    p_responses: Option<String>,
    #[serde(default)]
    p_chat: Option<String>,
    #[serde(default)]
    p_generate_content: Option<String>,
    #[serde(default)]
    model_messages: String,
    #[serde(default)]
    model_responses: String,
    #[serde(default)]
    model_chat: String,
    #[serde(default)]
    model_generate_content: String,
    #[serde(default)]
    notes: String,
}

impl TargetForm {
    fn protocols(&self) -> Vec<Protocol> {
        let mut out = Vec::new();
        if checkbox(&self.p_messages) {
            out.push(Protocol::Messages);
        }
        if checkbox(&self.p_responses) {
            out.push(Protocol::Responses);
        }
        if checkbox(&self.p_chat) {
            out.push(Protocol::Chat);
        }
        if checkbox(&self.p_generate_content) {
            out.push(Protocol::GenerateContent);
        }
        out
    }

    fn model_for(&self, protocol: Protocol) -> &str {
        match protocol {
            Protocol::Messages => self.model_messages.trim(),
            Protocol::Responses => self.model_responses.trim(),
            Protocol::Chat => self.model_chat.trim(),
            Protocol::GenerateContent => self.model_generate_content.trim(),
        }
    }
}

/// S1.11 validation: a ticked protocol must carry a model.
fn validate_target_form(form: &TargetForm) -> Result<(), String> {
    for protocol in form.protocols() {
        if form.model_for(protocol).is_empty() {
            return Err(format!("勾了 {} 就必须填这个协议的模型。", protocol.short()));
        }
    }
    if !(0..=3600).contains(&form.min_interval_secs) {
        return Err("最小间隔要在 0 到 3600 秒之间。".to_string());
    }
    let url = form.base_url.trim();
    if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("Base URL 要以 http:// 或 https:// 开头。".to_string());
    }
    Ok(())
}

fn target_model(id: i64, provider_id: i64, environment_id: i64, form: &TargetForm, existing: Option<&Target>) -> Target {
    Target {
        id,
        provider_id,
        environment_id,
        base_url: form.base_url.trim().to_string(),
        api_key: String::new(), // write-only via KeyUpdate
        share_id: form.share_id.trim().to_string(),
        protocols: form.protocols(),
        model_messages: form.model_messages.trim().to_string(),
        model_responses: form.model_responses.trim().to_string(),
        model_chat: form.model_chat.trim().to_string(),
        model_generate_content: form.model_generate_content.trim().to_string(),
        min_interval_secs: form.min_interval_secs,
        last_check_status: existing.map(|t| t.last_check_status.clone()).unwrap_or_default(),
        last_check_at: existing.and_then(|t| t.last_check_at),
        notes: form.notes.clone(),
        updated_at: 0,
    }
}

async fn target_form_options(state: &WebState, provider_id: i64, environment_id: i64) -> Result<(Vec<SelectOption>, Vec<SelectOption>), WebError> {
    Ok(state
        .app
        .db(move |conn| {
            let providers = store::list_providers(conn)?;
            let envs = store::list_environments(conn)?;
            Ok((
                providers
                    .iter()
                    .map(|p| SelectOption {
                        id: p.id,
                        name: p.name.clone(),
                        slug: String::new(),
                        provider_type: p.provider_type.clone(),
                        current: p.id == provider_id,
                    })
                    .collect::<Vec<_>>(),
                envs
                    .iter()
                    .map(|e| SelectOption {
                        id: e.id,
                        name: e.name.clone(),
                        slug: e.slug.clone(),
                        provider_type: String::new(),
                        current: e.id == environment_id,
                    })
                    .collect::<Vec<_>>(),
            ))
        })
        .await?)
}

pub(crate) async fn target_new(
    State(state): State<WebState>,
    Query(query): Query<TargetsQuery>,
) -> Result<Response, WebError> {
    let (providers, envs) = state
        .app
        .db(|conn| Ok((store::list_providers(conn)?, store::list_environments(conn)?)))
        .await?;
    let preselect_provider = query
        .provider
        .as_deref()
        .and_then(|key| providers.iter().find(|p| p.key == key))
        .map(|p| p.id)
        .unwrap_or_else(|| providers.first().map(|p| p.id).unwrap_or(0));
    let preselect_env = envs.first().map(|e| e.id).unwrap_or(0);
    let (provider_options, env_options) = target_form_options(&state, preselect_provider, preselect_env).await?;
    let page = TargetFormPage {
        nav: "providers",
        asset_version: ASSET_VERSION,
        toast: String::new(),
        is_new: true,
        error: String::new(),
        form_action: "/admin/targets/new".to_string(),
        provider_name: String::new(),
        env_name: String::new(),
        provider_options,
        env_options,
        pair_locked: false,
        base_url: String::new(),
        share_id: String::new(),
        has_key: false,
        key_tail: String::new(),
        min_interval_secs: 15,
        p_messages: false,
        p_responses: false,
        p_chat: false,
        p_generate_content: false,
        model_messages: String::new(),
        model_responses: String::new(),
        model_chat: String::new(),
        model_generate_content: String::new(),
        notes: String::new(),
    };
    Ok(render(&page)?.into_response())
}

pub(crate) async fn target_create(
    State(state): State<WebState>,
    ip: ClientIp,
    Form(form): Form<TargetForm>,
) -> Result<Response, WebError> {
    if let Err(msg) = validate_target_form(&form) {
        let (provider_options, env_options) = target_form_options(&state, form.provider_id, form.environment_id).await?;
        let mut page = new_target_page_from_form(&form, provider_options, env_options);
        page.error = msg;
        return Ok(render(&page)?.into_response());
    }
    // Verify the pairing exists before hitting the foreign keys.
    let pair_ok = state
        .app
        .db(move |conn| {
            Ok(store::get_provider(conn, form.provider_id)?.is_some()
                && store::get_environment(conn, form.environment_id)?.is_some())
        })
        .await?;
    if !pair_ok {
        return Err(WebError::bad_request("供应商或环境不存在。"));
    }
    let now = util::now_millis();
    let mut target = target_model(0, form.provider_id, form.environment_id, &form, None);
    // Creation takes the key verbatim; the clear checkbox is meaningless here.
    if checkbox(&form.api_key_clear) {
        target.api_key.clear();
    } else {
        target.api_key = form.api_key.trim().to_string();
    }
    let result = state.app.db(move |conn| store::insert_target(conn, &target, now)).await;
    match result {
        Ok(id) => {
            audit(&state, ip, "target_created", &format!("target #{} created", id)).await;
            Ok(saved_redirect("/admin/providers"))
        }
        Err(e) if is_unique_violation(&e) => {
            let (provider_options, env_options) = target_form_options(&state, form.provider_id, form.environment_id).await?;
            let mut page = new_target_page_from_form(&form, provider_options, env_options);
            page.error = "这个供应商在该环境下已经有目标了——请直接编辑现有目标。".to_string();
            Ok(render(&page)?.into_response())
        }
        Err(e) => Err(WebError::internal(e)),
    }
}

fn new_target_page_from_form(form: &TargetForm, provider_options: Vec<SelectOption>, env_options: Vec<SelectOption>) -> TargetFormPage {
    TargetFormPage {
        nav: "providers",
        asset_version: ASSET_VERSION,
        toast: String::new(),
        is_new: true,
        error: String::new(),
        form_action: "/admin/targets/new".to_string(),
        provider_name: String::new(),
        env_name: String::new(),
        provider_options,
        env_options,
        pair_locked: false,
        base_url: form.base_url.clone(),
        share_id: form.share_id.clone(),
        has_key: false,
        key_tail: String::new(),
        min_interval_secs: form.min_interval_secs,
        p_messages: checkbox(&form.p_messages),
        p_responses: checkbox(&form.p_responses),
        p_chat: checkbox(&form.p_chat),
        p_generate_content: checkbox(&form.p_generate_content),
        model_messages: form.model_messages.clone(),
        model_responses: form.model_responses.clone(),
        model_chat: form.model_chat.clone(),
        model_generate_content: form.model_generate_content.clone(),
        notes: form.notes.clone(),
    }
}

async fn load_target(state: &WebState, id: i64) -> Result<Target, WebError> {
    state
        .app
        .db(move |conn| store::get_target(conn, id))
        .await?
        .ok_or_else(|| WebError::not_found(format!("目标 #{} 不存在", id)))
}

pub(crate) async fn target_edit(
    State(state): State<WebState>,
    Path(id): Path<i64>,
) -> Result<Response, WebError> {
    let target = load_target(&state, id).await?;
    let (provider_name, env_name) = state
        .app
        .db(move |conn| {
            let p = store::get_provider(conn, target.provider_id)?;
            let e = store::get_environment(conn, target.environment_id)?;
            Ok((
                p.map(|p| p.name).unwrap_or_default(),
                e.map(|e| e.name).unwrap_or_default(),
            ))
        })
        .await?;
    let (provider_options, env_options) = target_form_options(&state, target.provider_id, target.environment_id).await?;
    let page = TargetFormPage {
        nav: "providers",
        asset_version: ASSET_VERSION,
        toast: String::new(),
        is_new: false,
        error: String::new(),
        form_action: format!("/admin/targets/{}", target.id),
        provider_name,
        env_name,
        provider_options,
        env_options,
        pair_locked: true,
        base_url: target.base_url.clone(),
        share_id: target.share_id.clone(),
        has_key: !target.api_key.is_empty(),
        key_tail: key_tail(&target.api_key),
        min_interval_secs: target.min_interval_secs,
        p_messages: target.serves(Protocol::Messages),
        p_responses: target.serves(Protocol::Responses),
        p_chat: target.serves(Protocol::Chat),
        p_generate_content: target.serves(Protocol::GenerateContent),
        model_messages: target.model_messages.clone(),
        model_responses: target.model_responses.clone(),
        model_chat: target.model_chat.clone(),
        model_generate_content: target.model_generate_content.clone(),
        notes: target.notes.clone(),
    };
    Ok(render(&page)?.into_response())
}

pub(crate) async fn target_update(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
    Form(form): Form<TargetForm>,
) -> Result<Response, WebError> {
    let existing = load_target(&state, id).await?;
    if let Err(msg) = validate_target_form(&form) {
        let (provider_options, env_options) = target_form_options(&state, existing.provider_id, existing.environment_id).await?;
        let mut page = new_target_page_from_form(&form, provider_options, env_options);
        page.is_new = false;
        page.pair_locked = true;
        page.form_action = format!("/admin/targets/{}", id);
        page.has_key = !existing.api_key.is_empty();
        page.key_tail = key_tail(&existing.api_key);
        page.error = msg;
        return Ok(render(&page)?.into_response());
    }
    let now = util::now_millis();
    // The pairing is immutable once created; disabled selects submit nothing.
    let target = target_model(id, existing.provider_id, existing.environment_id, &form, Some(&existing));
    let api_key = KeyUpdate::from_form(&form.api_key, checkbox(&form.api_key_clear));
    let result = state.app.db(move |conn| store::update_target(conn, &target, api_key, now)).await;
    match result {
        Ok(true) => {
            audit(&state, ip, "target_updated", &format!("target #{} updated", id)).await;
            Ok(saved_redirect("/admin/providers"))
        }
        Ok(false) => Err(WebError::not_found("目标不存在")),
        Err(e) => Err(WebError::internal(e)),
    }
}

pub(crate) async fn target_delete(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    ip: ClientIp,
) -> Result<Response, WebError> {
    let deleted = state.app.db(move |conn| store::delete_target(conn, id)).await?;
    if deleted {
        audit(&state, ip, "target_deleted", &format!("target #{} deleted", id)).await;
    }
    Ok(Redirect::to("/admin/providers").into_response())
}

// ===========================================================================
// General settings (S1.12)
// ===========================================================================

struct EnvSlugOption {
    slug: String,
    name: String,
    current: bool,
}

#[derive(Template)]
#[template(path = "web/settings.html")]
struct SettingsPage {
    nav: &'static str,
    asset_version: &'static str,
    toast: String,
    error: String,
    totp_configured: bool,
    concurrency: i64,
    daily_invocation_budget: i64,
    retry_on_error: i64,
    retry_backoff_secs: i64,
    s_basic: bool,
    s_tool: bool,
    s_multi_turn: bool,
    paused: bool,
    stale_after_days: i64,
    keep_sandboxes: String,
    artifact_retention_days: i64,
    min_free_disk_mb: i64,
    public_base_url: String,
    default_public_env: String,
    env_slugs: Vec<EnvSlugOption>,
    display_utc_offset_minutes: i64,
    public_rate_limit_per_min: i64,
    embed_default_lang: String,
    embed_frame_ancestors: String,
    public_show_models: bool,
    schedule: String,
    version_check_interval_mins: i64,
    webhook_url: String,
    contract_source_url: String,
    auto_run_on_version_change: bool,
}

pub(crate) async fn settings_page(
    State(state): State<WebState>,
    Query(flash): Query<FlashQuery>,
) -> Result<Response, WebError> {
    let (settings, envs) = state
        .app
        .db(|conn| Ok((store::load_settings(conn)?, store::list_environments(conn)?)))
        .await?;
    let totp_configured = super::auth_pages::totp_configured(&state).await?;
    let scenarios = &settings.default_scenarios;
    let page = SettingsPage {
        nav: "settings",
        asset_version: ASSET_VERSION,
        toast: flash.toast("已保存"),
        error: String::new(),
        totp_configured,
        concurrency: settings.concurrency,
        daily_invocation_budget: settings.daily_invocation_budget,
        retry_on_error: settings.retry_on_error,
        retry_backoff_secs: settings.retry_backoff_secs,
        s_basic: scenarios.contains(&Scenario::Basic),
        s_tool: scenarios.contains(&Scenario::Tool),
        s_multi_turn: scenarios.contains(&Scenario::MultiTurn),
        paused: settings.paused,
        stale_after_days: settings.stale_after_days,
        keep_sandboxes: settings.keep_sandboxes.clone(),
        artifact_retention_days: settings.artifact_retention_days,
        min_free_disk_mb: settings.min_free_disk_mb,
        public_base_url: settings.public_base_url.clone(),
        default_public_env: settings.default_public_env.clone(),
        env_slugs: envs
            .iter()
            .map(|e| EnvSlugOption {
                slug: e.slug.clone(),
                name: e.name.clone(),
                current: e.slug == settings.default_public_env,
            })
            .collect(),
        display_utc_offset_minutes: settings.display_utc_offset_minutes,
        public_rate_limit_per_min: settings.public_rate_limit_per_min,
        embed_default_lang: settings.embed_default_lang.clone(),
        embed_frame_ancestors: settings.embed_frame_ancestors.clone(),
        public_show_models: settings.public_show_models,
        schedule: settings.schedule.clone(),
        version_check_interval_mins: settings.version_check_interval_mins,
        webhook_url: settings.webhook_url.clone(),
        contract_source_url: settings.contract_source_url.clone(),
        auto_run_on_version_change: settings.auto_run_on_version_change,
    };
    Ok(render(&page)?.into_response())
}

#[derive(Debug, Deserialize)]
pub(crate) struct SettingsForm {
    #[serde(default)]
    concurrency: i64,
    #[serde(default)]
    daily_invocation_budget: i64,
    #[serde(default)]
    retry_on_error: i64,
    #[serde(default)]
    retry_backoff_secs: i64,
    #[serde(default)]
    s_basic: Option<String>,
    #[serde(default)]
    s_tool: Option<String>,
    #[serde(default)]
    s_multi_turn: Option<String>,
    #[serde(default)]
    paused: Option<String>,
    #[serde(default)]
    stale_after_days: i64,
    #[serde(default)]
    keep_sandboxes: String,
    #[serde(default)]
    artifact_retention_days: i64,
    #[serde(default)]
    min_free_disk_mb: i64,
    #[serde(default)]
    public_base_url: String,
    #[serde(default)]
    default_public_env: String,
    #[serde(default)]
    display_utc_offset_minutes: i64,
    #[serde(default)]
    public_rate_limit_per_min: i64,
    #[serde(default)]
    embed_default_lang: String,
    #[serde(default)]
    embed_frame_ancestors: String,
    #[serde(default)]
    public_show_models: Option<String>,
    #[serde(default)]
    schedule: String,
    #[serde(default)]
    version_check_interval_mins: i64,
    #[serde(default)]
    webhook_url: String,
    #[serde(default)]
    contract_source_url: String,
    #[serde(default)]
    auto_run_on_version_change: Option<String>,
}

fn bool_str(v: bool) -> &'static str {
    if v {
        "true"
    } else {
        "false"
    }
}

pub(crate) async fn settings_post(
    State(state): State<WebState>,
    ip: ClientIp,
    Form(form): Form<SettingsForm>,
) -> Result<Response, WebError> {
    // Validation: numeric rails plus enum-shaped strings. Auth-class keys are
    // not part of this form by design (PLAN §5 keeps them out of the UI).
    if !(1..=8).contains(&form.concurrency) {
        return Err(WebError::bad_request("并发数要在 1 到 8 之间。"));
    }
    if form.stale_after_days < 1 {
        return Err(WebError::bad_request("复验周期至少 1 天。"));
    }
    if !["none", "failed", "all"].contains(&form.keep_sandboxes.trim()) {
        return Err(WebError::bad_request("沙箱保留策略只能是 none / failed / all。"));
    }
    if !["zh", "en"].contains(&form.embed_default_lang.trim()) {
        return Err(WebError::bad_request("嵌入默认语言只能是 zh 或 en。"));
    }
    let schedule = form.schedule.trim();
    if !(schedule == "off" || schedule.is_empty() || schedule.starts_with("daily@")) {
        return Err(WebError::bad_request("定时运行只能是 off 或 daily@HH:MM。"));
    }

    let mut scenarios = Vec::new();
    if checkbox(&form.s_basic) {
        scenarios.push(Scenario::Basic);
    }
    if checkbox(&form.s_tool) {
        scenarios.push(Scenario::Tool);
    }
    if checkbox(&form.s_multi_turn) {
        scenarios.push(Scenario::MultiTurn);
    }

    let entries: Vec<(&'static str, String)> = vec![
        ("concurrency", form.concurrency.to_string()),
        ("daily_invocation_budget", form.daily_invocation_budget.to_string()),
        ("retry_on_error", form.retry_on_error.to_string()),
        ("retry_backoff_secs", form.retry_backoff_secs.to_string()),
        ("default_scenarios", Scenario::list_to_csv(&scenarios)),
        ("paused", bool_str(checkbox(&form.paused)).to_string()),
        ("stale_after_days", form.stale_after_days.to_string()),
        ("keep_sandboxes", form.keep_sandboxes.trim().to_string()),
        ("artifact_retention_days", form.artifact_retention_days.to_string()),
        ("min_free_disk_mb", form.min_free_disk_mb.to_string()),
        ("public_base_url", form.public_base_url.trim().to_string()),
        ("default_public_env", form.default_public_env.trim().to_string()),
        ("display_utc_offset_minutes", form.display_utc_offset_minutes.to_string()),
        ("public_rate_limit_per_min", form.public_rate_limit_per_min.to_string()),
        ("embed_default_lang", form.embed_default_lang.trim().to_string()),
        ("embed_frame_ancestors", form.embed_frame_ancestors.trim().to_string()),
        ("public_show_models", bool_str(checkbox(&form.public_show_models)).to_string()),
        ("schedule", schedule.to_string()),
        ("version_check_interval_mins", form.version_check_interval_mins.to_string()),
        ("webhook_url", form.webhook_url.trim().to_string()),
        ("contract_source_url", form.contract_source_url.trim().to_string()),
        (
            "auto_run_on_version_change",
            bool_str(checkbox(&form.auto_run_on_version_change)).to_string(),
        ),
    ];

    state
        .app
        .db(move |conn| {
            let tx = conn.unchecked_transaction()?;
            for (key, value) in &entries {
                store::set_setting(&tx, key, value)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
    audit(&state, ip, "settings_updated", "general settings updated").await;
    Ok(saved_redirect("/admin/settings"))
}
