//! Router share → validator share-card import planning and application.
//!
//! The network data arrives from `router_client`; this module deliberately
//! keeps the mapping logic pure and separately testable. Syncing imports
//! *every* invokable share as a share card; it never picks winners. The
//! operator selects a card in the UI, which is what writes the provider ×
//! environment target. Targets already pointing at a share are refreshed
//! from that share's fresh card data on each sync.

use crate::models::{Environment, KeyUpdate, Protocol, Provider, ShareCard, Target};
use crate::provider_icons;
use crate::router_client::{ModelRoutingShareView, ShareUpstreamModel, UserShareView};
use crate::store;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

pub const AUTO_IMPORT_MARKER: &str = "[router-auto-import]";

#[derive(Clone, Debug)]
pub struct SkippedShare {
    pub share_id: String,
    pub share_name: String,
    pub provider_type: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct CardPlan {
    // Remote App binding, independent of the validator's integer provider ID.
    pub zen_bindings: HashMap<(String, String), (String, String)>,
    /// One entry per (share, providerType) capability group. `environment_id`
    /// is still zero here; `apply_import` scopes the rows.
    pub cards: Vec<ShareCard>,
    pub skipped: Vec<SkippedShare>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct AppliedCard {
    pub action: String,
    pub provider_key: String,
    pub share_id: String,
    pub share_name: String,
    pub provider_type: String,
    pub protocols: Vec<String>,
    pub model: String,
    pub is_online: bool,
    pub is_selected: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ImportReport {
    pub shares_total: usize,
    pub cards_created: usize,
    pub cards_updated: usize,
    pub providers_created: usize,
    pub providers_reused: usize,
    pub targets_refreshed: usize,
    pub cards_retired: usize,
    pub targets_auto_switched: usize,
    pub targets_cleared: usize,
    pub providers_retired: usize,
    pub cards: Vec<AppliedCard>,
    pub skipped: Vec<SkippedShare>,
    pub warnings: Vec<String>,
}

/// Build the deterministic card plan. Every invokable share becomes a card;
/// nothing is silently dropped — unusable shares land in `skipped` with a
/// human-readable reason.
pub fn plan_cards(
    shares: &[UserShareView],
    routing: &[ModelRoutingShareView],
    now_ms: i64,
) -> CardPlan {
    // `/v1/me/model-routing` is the complete catalog of shares this account can
    // invoke (owner, ShareTo and free access). `/v1/me/shares` is narrower but
    // carries lifecycle metadata, so it is used as an enrichment overlay.
    let share_by_id: HashMap<&str, &UserShareView> = shares
        .iter()
        .map(|share| (share.share_id.as_str(), share))
        .collect();
    let mut plan = CardPlan::default();
    let mut seen = HashSet::new();

    for route_share in routing {
        seen.insert(route_share.share_id.as_str());
        let user_share = share_by_id.get(route_share.share_id.as_str()).copied();
        let share_name = user_share
            .map(|share| share.share_name.as_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(route_share.share_name.as_str())
            .to_string();
        let providerless_skip = |reason: &str| SkippedShare {
            share_id: route_share.share_id.clone(),
            share_name: share_name.clone(),
            provider_type: String::new(),
            reason: reason.to_string(),
        };
        let can_invoke = user_share.map(|share| share.can_invoke).unwrap_or(true);
        if !can_invoke {
            plan.skipped
                .push(providerless_skip("没有 share:invoke 权限"));
            continue;
        }
        let share_status = user_share
            .map(|share| share.share_status.as_str())
            .filter(|status| !status.trim().is_empty())
            .unwrap_or("active");
        if !share_status.eq_ignore_ascii_case("active") {
            plan.skipped.push(SkippedShare {
                share_id: route_share.share_id.clone(),
                share_name: share_name.clone(),
                provider_type: String::new(),
                reason: format!("share 状态是 {share_status}，不是 active"),
            });
            continue;
        }
        if user_share.is_some_and(|share| expired(&share.expires_at, now_ms)) {
            plan.skipped.push(providerless_skip("share 已过期"));
            continue;
        }
        let base_url = user_share
            .map(|share| share.tunnel_url.as_str())
            .filter(|url| !url.trim().is_empty())
            .unwrap_or(route_share.direct_api_url.as_str())
            .trim()
            .trim_end_matches('/')
            .to_string();
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            plan.skipped
                .push(providerless_skip("tunnelUrl 缺失或不是 HTTP 地址"));
            continue;
        }
        if route_share.app_capabilities.is_empty() {
            plan.skipped
                .push(providerless_skip("模型路由没有返回上游能力"));
            continue;
        }

        // A Share can bind different upstreams per app surface. Group those
        // capabilities by providerType inside this Share; each group becomes
        // one card in that provider's tab. Protocols are the union of the
        // surfaces that providerType actually exposes here.
        let mut capability_order: Vec<String> = Vec::new();
        let mut capabilities_by_type: HashMap<String, Vec<&crate::router_client::ShareCapability>> =
            HashMap::new();
        let mut missing_provider_type = 0usize;
        for capability in &route_share.app_capabilities {
            let provider_type = capability
                .provider_type
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or_default()
                .to_string();
            if provider_type.is_empty() {
                missing_provider_type += 1;
                continue;
            }
            let key = provider_type.to_ascii_lowercase();
            if !capabilities_by_type.contains_key(&key) {
                capability_order.push(key.clone());
            }
            capabilities_by_type
                .entry(key)
                .or_default()
                .push(capability);
        }
        if capability_order.is_empty() {
            plan.skipped.push(SkippedShare {
                share_id: route_share.share_id.clone(),
                share_name: share_name.clone(),
                provider_type: String::new(),
                reason: "模型路由能力缺少 providerType，无法对照合同矩阵".to_string(),
            });
            continue;
        }
        if missing_provider_type > 0 {
            plan.warnings.push(format!(
                "share {} 有 {} 个能力缺少 providerType，未纳入导入",
                route_share.share_id, missing_provider_type
            ));
        }

        let is_online = user_share
            .map(|share| share.is_online)
            .unwrap_or(route_share.is_online);
        let identity = &route_share.provider_identity;
        let family_id = identity
            .family_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("")
            .to_string();
        let access = if route_share.access.trim().is_empty() {
            if user_share
                .map(|share| share.free_access)
                .unwrap_or(route_share.free_access)
            {
                "free".to_string()
            } else {
                user_share
                    .map(|share| share.role.as_str())
                    .filter(|role| !role.trim().is_empty())
                    .unwrap_or("")
                    .to_string()
            }
        } else {
            route_share.access.trim().to_string()
        };
        for provider_key in capability_order {
            let capabilities = capabilities_by_type
                .get(&provider_key)
                .cloned()
                .unwrap_or_default();
            let provider_type = capabilities
                .first()
                .and_then(|capability| capability.provider_type.as_deref())
                .map(str::trim)
                .unwrap_or(&provider_key)
                .to_string();
            let mut apps = Vec::new();
            let mut protocol_models: Vec<(Protocol, String)> = Vec::new();
            let mut unsupported_apps = Vec::new();
            let mut saw_supported_app = false;
            let mut saw_model = false;
            for capability in &capabilities {
                let app = capability.app.trim();
                if app.is_empty() {
                    unsupported_apps.push("(empty)".to_string());
                    continue;
                }
                let Some(cap_protocols) = protocols_for_app(app) else {
                    unsupported_apps.push(app.to_string());
                    continue;
                };
                saw_supported_app = true;
                let mapped = choose_model(&capability.models);
                let is_passthrough = capability
                    .model_policy
                    .as_ref()
                    .map(|policy| policy.mode.trim().eq_ignore_ascii_case("passthrough"))
                    .unwrap_or(false);
                let model = match (mapped, is_passthrough) {
                    (Some(model), _) => Some(model),
                    (None, true) => {
                        let probed = probe_test_model(capability);
                        let source = if probed.is_some() {
                            "该 share 的测试模型"
                        } else {
                            "默认模型"
                        };
                        let fallback =
                            probed.or_else(|| passthrough_default_model(app).map(str::to_string));
                        if let Some(model) = &fallback {
                            plan.warnings.push(format!(
                                "share {} 的 {app} 能力模型策略为 passthrough（无模型映射），按{source} {model} 导入；如需其他模型请在 Router 侧调整该 Share 的配置",
                                route_share.share_id
                            ));
                        }
                        fallback
                    }
                    (None, false) => None,
                };
                let model = if let Some(filter) = capability
                    .model_policy
                    .as_ref()
                    .and_then(|p| p.request_filter.as_ref())
                {
                    let accepted = model.filter(|id| filter.allows(id));
                    if accepted.is_none() {
                        plan.warnings.push(format!(
                            "Share {} 的 {app} 候选模型受请求策略限制，已按允许范围筛选",
                            route_share.share_id
                        ));
                    }
                    accepted.or_else(|| {
                        filter
                            .models
                            .iter()
                            .find(|id| !id.trim().is_empty() && filter.allows(id))
                            .cloned()
                    })
                } else {
                    model
                };
                if let Some(model) = model {
                    saw_model = true;
                    if !apps.iter().any(|existing| existing == app) {
                        apps.push(app.to_string());
                    }
                    for protocol in cap_protocols {
                        if !protocol_models
                            .iter()
                            .any(|(existing, _)| *existing == protocol)
                        {
                            protocol_models.push((protocol, model.clone()));
                        }
                    }
                }
            }
            if !saw_supported_app {
                plan.skipped.push(SkippedShare {
                    share_id: route_share.share_id.clone(),
                    share_name: share_name.clone(),
                    provider_type: provider_type.clone(),
                    reason: format!("不支持的 appType `{}`", unsupported_apps.join("/")),
                });
                continue;
            }
            if !unsupported_apps.is_empty() {
                plan.warnings.push(format!(
                    "share {} 的 providerType {} 含不支持的 appType {}，已忽略",
                    route_share.share_id,
                    provider_type,
                    unsupported_apps.join("/")
                ));
            }
            if !saw_model || protocol_models.is_empty() {
                plan.skipped.push(SkippedShare {
                    share_id: route_share.share_id.clone(),
                    share_name: share_name.clone(),
                    provider_type: provider_type.clone(),
                    reason: "无法从模型映射推导请求模型".to_string(),
                });
                continue;
            }
            let provider_name = capabilities
                .iter()
                .filter_map(|capability| capability.provider_name.as_deref())
                .map(str::trim)
                .find(|value| !value.is_empty())
                .unwrap_or(&share_name)
                .to_string();
            let mut card = ShareCard {
                id: 0,
                environment_id: 0,
                share_id: route_share.share_id.clone(),
                provider_type,
                share_name: share_name.clone(),
                description: user_share
                    .and_then(|share| share.description.clone())
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                provider_name,
                base_url: base_url.clone(),
                app_type: apps.join("/"),
                protocols: protocol_models
                    .iter()
                    .map(|(protocol, _)| *protocol)
                    .collect(),
                model_messages: String::new(),
                model_responses: String::new(),
                model_chat: String::new(),
                model_generate_content: String::new(),
                icon: identity
                    .icon
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string(),
                icon_color: identity
                    .icon_color
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string(),
                family_id: if family_id.is_empty() {
                    format!("family.{}", provider_key)
                } else {
                    family_id.clone()
                },
                access: access.clone(),
                is_online,
                can_invoke,
                share_status: share_status.to_string(),
                tokens_used: user_share.map(|share| share.tokens_used).unwrap_or(0),
                token_limit: user_share.map(|share| share.token_limit).unwrap_or(0),
                parallel_limit: user_share.map(|share| share.parallel_limit).unwrap_or(0),
                active_requests: user_share.map(|share| share.active_requests).unwrap_or(0),
                requests_count: user_share.map(|share| share.requests_count).unwrap_or(0),
                expires_at: user_share
                    .map(|share| share.expires_at.clone())
                    .unwrap_or_default(),
                present: true,
                first_seen_at: 0,
                last_seen_at: 0,
            };
            for (protocol, model) in &protocol_models {
                match protocol {
                    Protocol::Messages => card.model_messages = model.clone(),
                    Protocol::Responses => card.model_responses = model.clone(),
                    Protocol::Chat => card.model_chat = model.clone(),
                    Protocol::GenerateContent => card.model_generate_content = model.clone(),
                }
            }
            if card.provider_type == "opencode_zen" {
                for app in ["claude", "codex"] {
                    let mut matches = capabilities.iter().filter(|cap| cap.app == app);
                    let Some(cap) = matches.next() else { continue };
                    if matches.next().is_some() {
                        continue;
                    }
                    if let Some(id) = cap
                        .provider_id
                        .as_deref()
                        .filter(|id| !id.trim().is_empty())
                    {
                        plan.zen_bindings.insert(
                            (card.share_id.clone(), app.to_owned()),
                            (id.to_owned(), card.base_url.clone()),
                        );
                    }
                }
            }
            plan.cards.push(card);
        }
    }

    for share in shares {
        if !seen.contains(share.share_id.as_str()) {
            plan.skipped.push(SkippedShare {
                share_id: share.share_id.clone(),
                share_name: share.share_name.clone(),
                provider_type: String::new(),
                reason: "不在模型路由的可调用资源里".to_string(),
            });
        }
    }

    plan.cards.sort_by(|a, b| {
        a.provider_type
            .cmp(&b.provider_type)
            .then_with(|| a.share_name.cmp(&b.share_name))
            .then_with(|| a.share_id.cmp(&b.share_id))
    });
    plan
}

fn protocols_for_app(app_type: &str) -> Option<Vec<Protocol>> {
    match app_type.trim().to_ascii_lowercase().as_str() {
        "claude" => Some(vec![Protocol::Messages]),
        "codex" => Some(vec![Protocol::Responses, Protocol::Chat]),
        "gemini" => Some(vec![Protocol::GenerateContent]),
        _ => None,
    }
}

/// Last-resort request models for passthrough shares whose probe has not
/// reported a model yet. The primary source is the share's own probe (test)
/// model — see `probe_test_model`; these static values only fire when the
/// Router has never probed the share.
fn passthrough_default_model(app: &str) -> Option<&'static str> {
    match app.trim().to_ascii_lowercase().as_str() {
        "claude" => Some("claude-sonnet-4-6"),
        "codex" => Some("gpt-6.2-sol"),
        "gemini" => Some("gemini-2.5-pro"),
        _ => None,
    }
}

/// The share's own probe (test) model: the Router health-checks each share by
/// actually calling the upstream with this model, so it is evidence-backed
/// for exactly this share — the right default for passthrough imports.
fn probe_test_model(capability: &crate::router_client::ShareCapability) -> Option<String> {
    [
        &capability.live_model_health_status,
        &capability.model_health_status,
    ]
    .into_iter()
    .filter_map(|status| status.as_ref())
    .filter_map(|status| status.model.as_deref())
    .map(str::trim)
    .find(|model| !model.is_empty())
    .map(str::to_string)
}

/// Request aliases are the mapping keys. The synthetic slots `model` and
/// `available` are not aliases, so there the upstream `actualModel` is the
/// only usable stable request value.
fn choose_model(models: &[ShareUpstreamModel]) -> Option<String> {
    for model in models {
        let slot = model.slot.trim();
        if !slot.is_empty() && slot != "model" && slot != "available" {
            return Some(slot.to_string());
        }
    }
    models
        .iter()
        .map(|model| model.actual_model.trim())
        .find(|model| !model.is_empty())
        .map(str::to_string)
}

pub(crate) fn expired(expires_at: &str, now_ms: i64) -> bool {
    chrono::DateTime::parse_from_rfc3339(expires_at.trim())
        .map(|at| at.timestamp_millis() <= now_ms)
        .unwrap_or(false)
}

/// Apply one plan inside the validator database. The Router user API token is
/// stored as both the environment default invoke key and the read token, per
/// the M1 decision not to persist the Router password.
///
/// Importing never writes targets by itself. The one target-affecting thing
/// it does is refresh rows that already point at an imported share, so a
/// re-announced tunnel URL or model mapping reaches the matrix without the
/// operator re-selecting the card.
pub fn apply_import(
    conn: &Connection,
    env: &Environment,
    plan: &CardPlan,
    api_token: &str,
    now: i64,
) -> Result<ImportReport> {
    let transaction = conn.unchecked_transaction()?;
    let conn = &*transaction;

    // The Router user API token doubles as the inference key and read token.
    // Only write when it actually rotated: a noop environment update still
    // bumps the embed revision, and syncs must stay quiet when nothing moved.
    // Compare against the stored row, not the caller's possibly-stale struct.
    let stored_keys: Option<(String, String)> = conn
        .query_row(
            "SELECT default_api_key, read_token FROM environments WHERE id = ?1",
            [env.id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let keys_current = stored_keys
        .as_ref()
        .map(|(key, token)| key == api_token && token == api_token)
        .unwrap_or(false);
    if !keys_current {
        let mut env_with_token = env.clone();
        env_with_token.default_api_key.clear();
        env_with_token.read_token.clear();
        store::update_environment(
            conn,
            &env_with_token,
            KeyUpdate::Set(api_token.to_string()),
            KeyUpdate::Set(api_token.to_string()),
            now,
        )?;
    }

    // Replace as a set so a removed App cannot keep using an old binding.
    let previous=conn.prepare("SELECT share_id,app,provider_id,base_url FROM zen_share_bindings WHERE environment_id=?1")?
    .query_map([env.id],|r|Ok(((r.get::<_,String>(0)?,r.get::<_,String>(1)?),(r.get::<_,String>(2)?,r.get::<_,String>(3)?))))?.collect::<rusqlite::Result<HashMap<_,_>>>()?;
    for key in previous.keys().chain(plan.zen_bindings.keys()) {
        if previous.get(key) != plan.zen_bindings.get(key) {
            conn.execute("UPDATE targets SET execution_revision=lower(hex(randomblob(16))) WHERE environment_id=?1 AND share_id=?2",rusqlite::params![env.id,key.0])?;
        }
    }
    let bindings = conn;
    bindings.execute(
        "DELETE FROM zen_share_bindings WHERE environment_id=?1",
        [env.id],
    )?;
    for ((share, app), (provider, base)) in &plan.zen_bindings {
        bindings.execute("INSERT INTO zen_share_bindings(environment_id,share_id,app,provider_id,base_url) VALUES (?1,?2,?3,?4,?5)", rusqlite::params![env.id, share, app, provider, base])?;
    }

    let mut report = ImportReport {
        skipped: plan.skipped.clone(),
        warnings: plan.warnings.clone(),
        ..ImportReport::default()
    };
    let mut providers = store::list_providers(conn)?;
    let mut used_keys: HashSet<String> = providers.iter().map(|p| p.key.clone()).collect();

    // Providers exist for every imported providerType, so tabs and matrix
    // columns are ready before the operator selects anything.
    let mut provider_by_type: HashMap<String, Provider> = HashMap::new();
    let mut ordered_types: Vec<String> = Vec::new();
    for card in &plan.cards {
        let key = card.provider_type.to_ascii_lowercase();
        if !ordered_types.contains(&key) {
            ordered_types.push(key);
        }
    }
    for type_key in ordered_types {
        let card_type = plan
            .cards
            .iter()
            .find(|card| card.provider_type.eq_ignore_ascii_case(&type_key))
            .map(|card| card.provider_type.clone())
            .unwrap_or(type_key.clone());
        if let Some(provider) = providers
            .iter()
            .find(|provider| provider.provider_type.eq_ignore_ascii_case(&type_key))
            .cloned()
        {
            report.providers_reused += 1;
            provider_by_type.insert(type_key, provider);
            continue;
        }
        let family_id = plan
            .cards
            .iter()
            .find(|card| card.provider_type.eq_ignore_ascii_case(&type_key))
            .map(|card| card.family_id.clone())
            .filter(|family| !family.is_empty())
            .unwrap_or_else(|| format!("family.{card_type}"));
        let icon = provider_icons::family_icon(&family_id)
            .unwrap_or("")
            .to_string();
        let provider_name = plan
            .cards
            .iter()
            .find(|card| card.provider_type.eq_ignore_ascii_case(&type_key))
            .map(|card| card.provider_name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| card_type.clone());
        let key = unique_provider_key(&card_type, &mut used_keys);
        let provider = Provider {
            id: 0,
            key: key.clone(),
            name: provider_name.clone(),
            name_en: provider_name,
            provider_type: card_type.clone(),
            family_id,
            icon,
            enabled: true,
            public: true,
            sort_order: 900,
            notes: format!("{AUTO_IMPORT_MARKER} 由 Router 同步自动创建。"),
        };
        let id = store::insert_provider(conn, &provider, now)?;
        report.providers_created += 1;
        let mut inserted = provider;
        inserted.id = id;
        providers.push(inserted.clone());
        provider_by_type.insert(type_key, inserted);
    }

    // Upsert the cards themselves.
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for card in &plan.cards {
        let mut row = card.clone();
        row.environment_id = env.id;
        let (_, created) = store::upsert_share_card(conn, &row, now)?;
        if created {
            report.cards_created += 1;
        } else {
            report.cards_updated += 1;
        }
        seen.insert((card.share_id.clone(), card.provider_type.clone()));
    }
    let retired = store::retire_absent_share_cards(conn, env.id, &seen)?;
    report.cards_retired = retired.len();
    if !retired.is_empty() {
        let vanished: HashSet<(String, String)> = retired.into_iter().collect();
        let targets_now = store::list_targets_for_environment(conn, env.id)?;
        for target in &targets_now {
            if target.share_id.trim().is_empty() {
                continue;
            }
            let Some(provider) = providers.iter().find(|p| p.id == target.provider_id) else {
                continue;
            };
            let key = (target.share_id.clone(), provider.provider_type.clone());
            let key_lower = (
                target.share_id.clone(),
                provider.provider_type.to_lowercase(),
            );
            if !vanished.contains(&key) && !vanished.contains(&key_lower) {
                continue;
            }
            store::delete_target(conn, target.id)?;
            report.targets_cleared += 1;
            report.warnings.push(format!(
                "Share {} 已撤回或不可用，{} 的测试目标已留空，请重新选择",
                target.share_id, provider.name
            ));
        }
    }
    // Keep the provider row and its audit history even when no card survives.

    // Refresh targets that already follow an imported share. Api keys, custom
    // intervals and operator notes survive; only the Router-owned projection
    // (URL, protocols, models) moves. Nothing is written when the projection
    // is unchanged, so embed revisions stay quiet on noop syncs.
    let targets = store::list_targets_for_environment(conn, env.id)?;
    for target in &targets {
        if target.share_id.trim().is_empty() {
            continue;
        }
        let Some(provider) = providers.iter().find(|p| p.id == target.provider_id) else {
            continue;
        };
        let Some(card) = plan.cards.iter().find(|card| {
            card.share_id == target.share_id
                && card
                    .provider_type
                    .eq_ignore_ascii_case(&provider.provider_type)
        }) else {
            continue;
        };
        let unchanged = target.base_url == card.base_url
            && target.protocols == card.protocols
            && target.model_messages == card.model_messages
            && target.model_responses == card.model_responses
            && target.model_chat == card.model_chat
            && target.model_generate_content == card.model_generate_content;
        if unchanged {
            continue;
        }
        let mut updated = target.clone();
        updated.base_url = card.base_url.clone();
        updated.protocols = card.protocols.clone();
        updated.model_messages = card.model_messages.clone();
        updated.model_responses = card.model_responses.clone();
        updated.model_chat = card.model_chat.clone();
        updated.model_generate_content = card.model_generate_content.clone();
        if updated.notes.trim().is_empty() {
            updated.notes = format!(
                "{AUTO_IMPORT_MARKER} 跟随 Router share {} 同步。",
                card.share_id
            );
        }
        store::update_target(
            conn,
            &updated,
            if target.base_url == updated.base_url {
                KeyUpdate::Keep
            } else {
                KeyUpdate::Clear
            },
            now,
        )?;
        report.targets_refreshed += 1;
    }

    // Report rows: every imported card, marked when it is the current target.
    for card in &plan.cards {
        let provider = provider_by_type.get(&card.provider_type.to_ascii_lowercase());
        let is_selected = provider
            .and_then(|provider| {
                targets
                    .iter()
                    .find(|target| target.provider_id == provider.id)
            })
            .map(|target| target.share_id == card.share_id)
            .unwrap_or(false);
        let created_now = report.cards_created > 0; // granular action per row is noise; keep simple marker
        let _ = created_now;
        report.cards.push(AppliedCard {
            action: "imported".to_string(),
            provider_key: provider.map(|p| p.key.clone()).unwrap_or_default(),
            share_id: card.share_id.clone(),
            share_name: card.share_name.clone(),
            provider_type: card.provider_type.clone(),
            protocols: card
                .protocols
                .iter()
                .map(|p| p.short().to_string())
                .collect(),
            model: model_summary(card),
            is_online: card.is_online,
            is_selected,
        });
    }

    transaction.commit()?;
    Ok(report)
}

/// Select a share card as the test target of its provider in this
/// environment. Creates or reuses the provider row, then upserts the target.
/// Operator interval tuning survives a re-select; the
/// share projection itself always comes from the card. Returns
/// `(provider, target_id, created_target)`.
pub fn select_share_card(
    conn: &Connection,
    card: &ShareCard,
    now: i64,
) -> Result<(Provider, i64, bool)> {
    let providers = store::list_providers(conn)?;
    let provider = match providers
        .iter()
        .find(|provider| {
            provider
                .provider_type
                .eq_ignore_ascii_case(&card.provider_type)
        })
        .cloned()
    {
        Some(provider) => provider,
        None => {
            let mut used_keys: HashSet<String> = providers.iter().map(|p| p.key.clone()).collect();
            let key = unique_provider_key(&card.provider_type, &mut used_keys);
            let family_id = if card.family_id.is_empty() {
                format!("family.{}", card.provider_type)
            } else {
                card.family_id.clone()
            };
            let provider = Provider {
                id: 0,
                key,
                name: card.provider_name.clone(),
                name_en: card.provider_name.clone(),
                provider_type: card.provider_type.clone(),
                family_id: family_id.clone(),
                icon: provider_icons::family_icon(&family_id)
                    .unwrap_or("")
                    .to_string(),
                enabled: true,
                public: true,
                sort_order: 900,
                notes: format!("{AUTO_IMPORT_MARKER} 由 Router 同步自动创建。"),
            };
            let id = store::insert_provider(conn, &provider, now)?;
            let mut inserted = provider;
            inserted.id = id;
            inserted
        }
    };

    let existing = store::get_target_by_pair(conn, provider.id, card.environment_id)?;
    let notes = format!(
        "{AUTO_IMPORT_MARKER} 已选择 Router share {}（{}）；协议和模型按路由能力推导。",
        card.share_id, card.share_name
    );
    match existing {
        Some(mut target) => {
            let key = if target.share_id == card.share_id && target.base_url == card.base_url {
                KeyUpdate::Keep
            } else {
                KeyUpdate::Clear
            };
            target.base_url = card.base_url.clone();
            target.share_id = card.share_id.clone();
            target.protocols = card.protocols.clone();
            target.model_messages = card.model_messages.clone();
            target.model_responses = card.model_responses.clone();
            target.model_chat = card.model_chat.clone();
            target.model_generate_content = card.model_generate_content.clone();
            if target.notes.is_empty() || target.notes.contains(AUTO_IMPORT_MARKER) {
                target.notes = notes;
            }
            store::update_target(conn, &target, key, now)?;
            Ok((provider, target.id, false))
        }
        None => {
            let target = Target {
                id: 0,
                provider_id: provider.id,
                environment_id: card.environment_id,
                base_url: card.base_url.clone(),
                api_key: String::new(),
                share_id: card.share_id.clone(),
                protocols: card.protocols.clone(),
                model_messages: card.model_messages.clone(),
                model_responses: card.model_responses.clone(),
                model_chat: card.model_chat.clone(),
                model_generate_content: card.model_generate_content.clone(),
                min_interval_secs: 15,
                last_check_status: String::new(),
                last_check_at: None,
                notes,
                updated_at: 0,
            };
            let id = store::insert_target(conn, &target, now)?;
            Ok((provider, id, true))
        }
    }
}

fn model_summary(card: &ShareCard) -> String {
    let mut groups: Vec<(&str, Vec<&'static str>)> = Vec::new();
    for protocol in &card.protocols {
        let model = card.model_for(*protocol);
        if model.is_empty() {
            continue;
        }
        if let Some((_, protocols)) = groups.iter_mut().find(|(existing, _)| *existing == model) {
            protocols.push(protocol.short());
        } else {
            groups.push((model, vec![protocol.short()]));
        }
    }
    groups
        .into_iter()
        .map(|(model, protocols)| format!("{}={}", protocols.join("/"), model))
        .collect::<Vec<_>>()
        .join("; ")
}

fn unique_provider_key(provider_type: &str, used: &mut HashSet<String>) -> String {
    let mut base = String::new();
    let mut last_dash = false;
    for ch in provider_type.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            base.push(ch);
            last_dash = false;
        } else if !last_dash {
            base.push('-');
            last_dash = true;
        }
    }
    let base = base.trim_matches('-').chars().take(56).collect::<String>();
    let base = if base.is_empty() {
        "router-provider".to_string()
    } else {
        base
    };
    let mut candidate = base.clone();
    for index in 2..1000 {
        if !used.contains(&candidate) {
            used.insert(candidate.clone());
            return candidate;
        }
        candidate = format!("{}-{}", base, index);
    }
    panic!("unable to allocate provider key")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router_client::{ProviderIdentityView, ShareCapability, ShareUpstreamModel};

    fn share(id: &str, _app: &str, online: bool) -> UserShareView {
        UserShareView {
            share_id: id.into(),
            share_name: format!("Share {id}"),
            can_invoke: true,
            tunnel_url: format!("https://{id}.example.com"),
            share_status: "active".into(),
            expires_at: "2999-01-01T00:00:00Z".into(),
            is_online: online,
            description: None,
            subdomain: id.into(),
            role: "owner".into(),
            free_access: false,
            app_type: "claude".into(),
            token_limit: -1,
            parallel_limit: 4,
            tokens_used: 1234,
            requests_count: 12,
            active_requests: 1,
            created_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn routing(id: &str, app: &str, provider_type: &str) -> ModelRoutingShareView {
        ModelRoutingShareView {
            share_id: id.into(),
            share_name: format!("Share {id}"),
            direct_api_url: format!("https://{id}.example.com"),
            apps: vec![app.into()],
            is_online: true,
            app_capabilities: vec![ShareCapability {
                provider_id: None,
                app: app.into(),
                provider_name: Some("Provider".into()),
                provider_type: Some(provider_type.into()),
                models: vec![ShareUpstreamModel {
                    slot: "alias-model".into(),
                    actual_model: "upstream-model".into(),
                }],
                model_policy: None,
                model_health_status: None,
                live_model_health_status: None,
            }],
            provider_identity: ProviderIdentityView {
                family_id: Some(format!("family.{provider_type}")),
                icon: Some("openai".into()),
                ..ProviderIdentityView::default()
            },
            subdomain: id.into(),
            access: "owner".into(),
            free_access: false,
        }
    }

    fn capability(app: &str, provider_type: &str, slot: &str) -> ShareCapability {
        ShareCapability {
            provider_id: None,
            app: app.into(),
            provider_name: Some(format!("{provider_type} provider")),
            provider_type: Some(provider_type.into()),
            models: vec![ShareUpstreamModel {
                slot: slot.into(),
                actual_model: "upstream-model".into(),
            }],
            model_policy: None,
            model_health_status: None,
            live_model_health_status: None,
        }
    }

    fn passthrough_capability(app: &str, provider_type: &str) -> ShareCapability {
        ShareCapability {
            provider_id: None,
            app: app.into(),
            provider_name: Some(format!("{provider_type} provider")),
            provider_type: Some(provider_type.into()),
            models: Vec::new(),
            model_policy: Some(crate::router_client::ShareModelPolicyView {
                mode: "passthrough".into(),
                request_filter: None,
            }),
            model_health_status: None,
            live_model_health_status: None,
        }
    }

    fn passthrough_capability_with_probe(
        app: &str,
        provider_type: &str,
        probe_model: &str,
    ) -> ShareCapability {
        let mut capability = passthrough_capability(app, provider_type);
        capability.live_model_health_status =
            Some(crate::router_client::ShareModelHealthStatusView {
                model: Some(probe_model.into()),
            });
        capability
    }

    #[test]
    fn passthrough_share_imports_with_default_model_instead_of_skipping() {
        let shares = vec![share("lobhug", "claude", true)];
        let mut route = routing("lobhug", "claude", "claude_oauth");
        route.app_capabilities = vec![passthrough_capability("claude", "claude_oauth")];
        let plan = plan_cards(&shares, &[route], 0);
        assert!(
            plan.skipped.is_empty(),
            "passthrough shares must not be skipped: {:?}",
            plan.skipped
        );
        assert_eq!(plan.cards.len(), 1);
        let card = &plan.cards[0];
        assert_eq!(card.provider_type, "claude_oauth");
        assert_eq!(card.model_messages, "claude-sonnet-4-6");
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("passthrough") && w.contains("claude-sonnet-4-6")));
    }

    #[test]
    fn passthrough_share_prefers_its_own_probe_test_model() {
        let shares = vec![share("lobhug", "claude", true)];
        let mut route = routing("lobhug", "claude", "claude_oauth");
        route.app_capabilities = vec![passthrough_capability_with_probe(
            "claude",
            "claude_oauth",
            "claude-haiku-4-5-20251001",
        )];
        let plan = plan_cards(&shares, &[route], 0);
        assert_eq!(plan.cards.len(), 1);
        assert_eq!(
            plan.cards[0].model_messages, "claude-haiku-4-5-20251001",
            "the share's own probe model wins over the static default"
        );
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("测试模型") && w.contains("claude-haiku-4-5-20251001")));

        // Canonical status is the fallback when live evidence is absent.
        let mut route = routing("lobhug", "claude", "claude_oauth");
        let mut cap = passthrough_capability_with_probe(
            "claude",
            "claude_oauth",
            "claude-haiku-4-5-20251001",
        );
        cap.model_health_status = cap.live_model_health_status.clone();
        cap.live_model_health_status = None;
        route.app_capabilities = vec![cap];
        let plan = plan_cards(&shares, &[route], 0);
        assert_eq!(plan.cards[0].model_messages, "claude-haiku-4-5-20251001");
    }

    #[test]
    fn empty_models_without_passthrough_policy_still_skips() {
        let shares = vec![share("bare", "claude", true)];
        let mut route = routing("bare", "claude", "claude_oauth");
        let mut cap = passthrough_capability("claude", "claude_oauth");
        cap.model_policy = None;
        route.app_capabilities = vec![cap];
        let plan = plan_cards(&shares, &[route], 0);
        assert_eq!(plan.cards.len(), 0);
        assert_eq!(plan.skipped.len(), 1);
        assert!(plan.skipped[0].reason.contains("无法从模型映射推导"));
    }

    #[test]
    fn every_invokable_share_becomes_a_card() {
        let shares = vec![
            share("offline", "codex", false),
            share("online", "codex", true),
            share("claude", "claude", true),
        ];
        let routing = vec![
            routing("offline", "codex", "codex_oauth"),
            routing("online", "codex", "codex_oauth"),
            routing("claude", "claude", "claude_oauth"),
        ];
        let plan = plan_cards(&shares, &routing, 0);
        assert_eq!(
            plan.cards.len(),
            3,
            "duplicates are cards too; selection is the operator's"
        );
        assert!(plan
            .cards
            .iter()
            .any(|c| c.share_id == "offline" && !c.is_online));
        assert!(plan.skipped.is_empty());
    }

    #[test]
    fn derives_protocols_and_prefers_mapping_slot() {
        let shares = vec![share("s", "codex", true)];
        let routing = vec![routing("s", "codex", "codex_oauth")];
        let plan = plan_cards(&shares, &routing, 0);
        let card = &plan.cards[0];
        assert_eq!(card.protocols, vec![Protocol::Responses, Protocol::Chat]);
        assert_eq!(card.model_responses, "alias-model");
        assert_eq!(card.model_chat, "alias-model");
        assert_eq!(card.icon, "openai");
        assert_eq!(card.family_id, "family.codex_oauth");
        assert_eq!(card.access, "owner");
        assert_eq!(card.tokens_used, 1234);
        assert_eq!(card.token_limit, -1);
    }

    #[test]
    fn unions_protocols_for_same_provider_type_across_app_capabilities() {
        let shares = vec![share("multi", "claude", true)];
        let mut route = routing("multi", "claude", "devin_oauth");
        route.apps = vec!["claude".into(), "codex".into()];
        route.app_capabilities = vec![
            capability("claude", "devin_oauth", "claude-alias"),
            capability("codex", "devin_oauth", "codex-alias"),
        ];
        let plan = plan_cards(&shares, &[route], 0);
        assert_eq!(plan.cards.len(), 1);
        let card = &plan.cards[0];
        assert_eq!(card.app_type, "claude/codex");
        assert_eq!(
            card.protocols,
            vec![Protocol::Messages, Protocol::Responses, Protocol::Chat]
        );
        assert_eq!(card.model_messages, "claude-alias");
        assert_eq!(card.model_responses, "codex-alias");
        assert_eq!(card.model_chat, "codex-alias");
    }

    #[test]
    fn distinct_provider_types_in_one_share_are_distinct_cards() {
        let shares = vec![share("multi", "claude", true)];
        let mut route = routing("multi", "claude", "claude_oauth");
        route.apps = vec!["claude".into(), "codex".into()];
        route.app_capabilities = vec![
            capability("claude", "claude_oauth", "claude-alias"),
            capability("codex", "codex_oauth", "codex-alias"),
        ];
        let plan = plan_cards(&shares, &[route], 0);
        assert_eq!(plan.cards.len(), 2);
        assert!(plan
            .cards
            .iter()
            .any(|c| c.provider_type == "claude_oauth" && c.protocols == vec![Protocol::Messages]));
        assert!(plan.cards.iter().any(|c| c.provider_type == "codex_oauth"
            && c.protocols == vec![Protocol::Responses, Protocol::Chat]));
    }

    #[test]
    fn synthetic_slots_use_actual_model() {
        let models = vec![
            ShareUpstreamModel {
                slot: "model".into(),
                actual_model: "gpt-5".into(),
            },
            ShareUpstreamModel {
                slot: "available".into(),
                actual_model: "gpt-4".into(),
            },
        ];
        assert_eq!(choose_model(&models).as_deref(), Some("gpt-5"));
    }

    #[test]
    fn expired_or_inactive_shares_are_skipped() {
        let mut inactive = share("inactive", "codex", true);
        inactive.share_status = "paused".into();
        let mut expired_share = share("expired", "codex", true);
        expired_share.expires_at = "2000-01-01T00:00:00Z".into();
        let shares = vec![inactive, expired_share];
        let routing = vec![
            routing("inactive", "codex", "codex_oauth"),
            routing("expired", "codex", "codex_oauth"),
        ];
        let plan = plan_cards(&shares, &routing, 1_700_000_000_000);
        assert!(plan.cards.is_empty());
        assert_eq!(plan.skipped.len(), 2);
    }

    #[test]
    fn provider_keys_are_valid_and_unique() {
        let mut used = HashSet::new();
        let a = unique_provider_key("codex_oauth", &mut used);
        let b = unique_provider_key("codex_oauth", &mut used);
        assert_eq!(a, "codex-oauth");
        assert_eq!(b, "codex-oauth-2");
    }

    fn environment() -> Environment {
        Environment {
            id: 0,
            slug: "test".into(),
            name: "Test".into(),
            router_url: "https://router.example".into(),
            admin_email: "admin@example.com".into(),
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
        }
    }

    fn card(provider_type: &str, share_id: &str) -> ShareCard {
        ShareCard {
            id: 0,
            environment_id: 0,
            share_id: share_id.into(),
            provider_type: provider_type.into(),
            share_name: format!("Share {share_id}"),
            description: String::new(),
            provider_name: "Provider".into(),
            base_url: format!("https://{share_id}.example.com"),
            app_type: "codex".into(),
            protocols: vec![Protocol::Responses, Protocol::Chat],
            model_messages: String::new(),
            model_responses: "alias-model".into(),
            model_chat: "alias-model".into(),
            model_generate_content: String::new(),
            icon: "openai".into(),
            icon_color: String::new(),
            family_id: format!("family.{provider_type}"),
            access: "owner".into(),
            is_online: true,
            can_invoke: true,
            share_status: "active".into(),
            tokens_used: 100,
            token_limit: -1,
            parallel_limit: 4,
            active_requests: 0,
            requests_count: 10,
            expires_at: "2999-01-01T00:00:00Z".into(),
            present: true,
            first_seen_at: 0,
            last_seen_at: 0,
        }
    }

    fn plan_with(cards: Vec<ShareCard>) -> CardPlan {
        CardPlan {
            cards,
            ..CardPlan::default()
        }
    }

    fn codex_provider() -> Provider {
        Provider {
            id: 0,
            key: "codex-oauth".into(),
            name: "Codex".into(),
            name_en: "Codex".into(),
            provider_type: "codex_oauth".into(),
            family_id: "family.codex_oauth".into(),
            icon: "codex-oauth".into(),
            enabled: true,
            public: true,
            sort_order: 0,
            notes: String::new(),
        }
    }

    #[test]
    fn apply_creates_cards_and_provider_but_no_target() {
        let db = crate::db::Db::open_memory().unwrap();
        db.with(|conn| {
            let mut env = environment();
            let env_id = store::insert_environment(conn, &env, 1)?;
            env.id = env_id;
            let plan = plan_with(vec![card("codex_oauth", "share-a")]);
            let report = apply_import(conn, &env, &plan, "user-api-token", 2)?;
            assert_eq!(report.providers_created, 1);
            assert_eq!(report.cards_created, 1);
            let stored_env = store::get_environment(conn, env_id)?.unwrap();
            assert_eq!(stored_env.default_api_key, "user-api-token");
            assert_eq!(stored_env.read_token, "user-api-token");
            let provider = store::list_providers(conn)?
                .into_iter()
                .find(|p| p.provider_type == "codex_oauth")
                .unwrap();
            assert_eq!(provider.key, "codex-oauth");
            assert!(
                store::get_target_by_pair(conn, provider.id, env_id)?.is_none(),
                "import must not create targets; selection is manual"
            );
            let cards = store::list_share_cards_for_environment(conn, env_id)?;
            assert_eq!(cards.len(), 1);
            assert_eq!(cards[0].share_id, "share-a");
            assert_eq!(cards[0].model_responses, "alias-model");
            assert!(cards[0].present);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn zen_bindings_replace_per_app_without_guessing_remote_ids() {
        let db = crate::db::Db::open_memory().unwrap();
        let mut route = routing("s", "claude", "opencode_zen");
        route.app_capabilities[0].provider_id = Some("remote-a".into());
        let mut codex = capability("codex", "opencode_zen", "model");
        codex.provider_id = Some("remote-b".into());
        route.app_capabilities.push(codex);
        route.apps.push("codex".into());
        let plan = plan_cards(&[share("s", "claude", true)], &[route], 1);
        assert_eq!(plan.zen_bindings.len(), 2);
        db.with(|conn| {
            let mut env = environment();
            env.id = store::insert_environment(conn, &env, 1)?;
            apply_import(conn, &env, &plan, "token", 2)?;
            for (app, id) in [("claude", "remote-a"), ("codex", "remote-b")] {
                let value: String = conn.query_row(
                    "SELECT provider_id FROM zen_share_bindings WHERE app=?1",
                    [app],
                    |r| r.get(0),
                )?;
                assert_eq!(value, id);
            }
            apply_import(conn, &env, &CardPlan::default(), "token", 3)?;
            assert_eq!(
                conn.query_row("SELECT count(*) FROM zen_share_bindings", [], |r| r
                    .get::<_, u32>(0))?,
                0
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn failed_sync_rolls_back_every_projection() {
        crate::db::Db::open_memory().unwrap().with(|c|{
            let mut env=environment();
            env.id=store::insert_environment(c,&env,1)?;
            apply_import(c,&env,&plan_with(vec![card("codex_oauth","original")]),"first",2)?;
            c.execute_batch("CREATE TRIGGER fail_insert BEFORE INSERT ON share_cards BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
            assert!(apply_import(c,&env,&plan_with(vec![card("new_type","new")]),"second",3).is_err());
            assert_eq!(store::list_providers(c)?.len(),1);
            assert_eq!(store::get_environment(c,env.id)?.unwrap().default_api_key,"first");
            assert_eq!(store::list_share_cards(c)?[0].share_id,"original");
            Ok(())
        }).unwrap();
    }

    #[test]
    fn select_card_writes_target_and_preserves_operator_tuning() {
        let db = crate::db::Db::open_memory().unwrap();
        db.with(|conn| {
            let mut env = environment();
            let env_id = store::insert_environment(conn, &env, 1)?;
            env.id = env_id;
            let plan = plan_with(vec![
                card("codex_oauth", "share-a"),
                card("codex_oauth", "share-b"),
            ]);
            apply_import(conn, &env, &plan, "token", 2)?;
            let cards = store::list_share_cards_for_environment(conn, env_id)?;
            let card_a = cards.iter().find(|c| c.share_id == "share-a").unwrap();
            let (provider, target_id, created) = select_share_card(conn, card_a, 3)?;
            assert!(created);
            let target = store::get_target(conn, target_id)?.unwrap();
            assert_eq!(target.share_id, "share-a");
            assert_eq!(target.provider_id, provider.id);
            assert_eq!(target.model_responses, "alias-model");
            assert!(target.notes.contains(AUTO_IMPORT_MARKER));

            // Operator tuning then a re-select of a different card: the tuning
            // survives, the share projection switches.
            let mut tuned = target.clone();
            tuned.min_interval_secs = 42;
            store::update_target(conn, &tuned, KeyUpdate::Set("custom-key".into()), 4)?;
            let card_b = cards.iter().find(|c| c.share_id == "share-b").unwrap();
            let (_, target_id2, created2) = select_share_card(conn, card_b, 5)?;
            assert!(!created2);
            assert_eq!(target_id2, target_id);
            let target = store::get_target(conn, target_id)?.unwrap();
            assert_eq!(target.share_id, "share-b");
            assert_eq!(target.min_interval_secs, 42);
            assert!(
                target.api_key.is_empty(),
                "a credential must not follow a different Share"
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn sync_refreshes_selected_target_projection_only_when_changed() {
        let db = crate::db::Db::open_memory().unwrap();
        db.with(|conn| {
            let mut env = environment();
            let env_id = store::insert_environment(conn, &env, 1)?;
            env.id = env_id;
            let plan = plan_with(vec![card("codex_oauth", "share-a")]);
            let report = apply_import(conn, &env, &plan, "token", 2)?;
            assert_eq!(report.targets_refreshed, 0);
            let cards = store::list_share_cards_for_environment(conn, env_id)?;
            select_share_card(conn, &cards[0], 3)?;

            // A noop re-sync must not touch the target or the embed revision.
            let before = store::get_target_by_pair(
                conn,
                store::list_providers(conn)?
                    .into_iter()
                    .find(|p| p.provider_type == "codex_oauth")
                    .unwrap()
                    .id,
                env_id,
            )?
            .unwrap();
            let revision_before: i64 = conn.query_row(
                "SELECT revision FROM environments WHERE id = ?1",
                [env_id],
                |row| row.get(0),
            )?;
            let report = apply_import(
                conn,
                &env,
                &plan_with(vec![card("codex_oauth", "share-a")]),
                "token",
                4,
            )?;
            assert_eq!(report.targets_refreshed, 0);
            assert_eq!(report.cards_updated, 1);
            let revision_after: i64 = conn.query_row(
                "SELECT revision FROM environments WHERE id = ?1",
                [env_id],
                |row| row.get(0),
            )?;
            assert_eq!(
                revision_before, revision_after,
                "noop sync keeps revision quiet"
            );
            drop(before);

            // Once the upstream projection changes, the target follows.
            let mut moved = card("codex_oauth", "share-a");
            moved.base_url = "https://moved.example.com".into();
            moved.model_responses = "new-model".into();
            let report = apply_import(conn, &env, &plan_with(vec![moved]), "token", 5)?;
            assert_eq!(report.targets_refreshed, 1);
            let provider = store::list_providers(conn)?
                .into_iter()
                .find(|p| p.provider_type == "codex_oauth")
                .unwrap();
            let target = store::get_target_by_pair(conn, provider.id, env_id)?.unwrap();
            assert_eq!(target.base_url, "https://moved.example.com");
            assert_eq!(target.model_responses, "new-model");
            assert_eq!(target.model_chat, "alias-model");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn vanished_shares_are_deleted_and_target_cleared_without_survivor() {
        let db = crate::db::Db::open_memory().unwrap();
        db.with(|conn| {
            let mut env = environment();
            let env_id = store::insert_environment(conn, &env, 1)?;
            env.id = env_id;
            let plan = plan_with(vec![
                card("codex_oauth", "share-a"),
                card("codex_oauth", "share-b"),
            ]);
            apply_import(conn, &env, &plan, "token", 2)?;
            let cards = store::list_share_cards_for_environment(conn, env_id)?;
            select_share_card(
                conn,
                cards.iter().find(|c| c.share_id == "share-a").unwrap(),
                3,
            )?;

            // Both shares vanish: every card is deleted outright — no ghost
            // state — and the target, with no surviving share to adopt, is
            // cleared so the provider falls back to unconfigured.
            let report = apply_import(conn, &env, &plan_with(vec![]), "token", 4)?;
            assert_eq!(report.cards_retired, 2);
            assert_eq!(report.targets_cleared, 1);
            assert_eq!(report.targets_auto_switched, 0);
            assert!(
                report.warnings.iter().any(|w| w.contains("已留空")),
                "clear warning mentions the empty outcome"
            );
            let remaining = store::list_share_cards_for_environment(conn, env_id)?;
            assert_eq!(remaining.len(), 0, "no cards survive, ghosts included");
            assert_eq!(report.providers_retired, 0);
            assert!(store::list_providers(conn)?
                .iter()
                .any(|p| p.provider_type == "codex_oauth"));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn vanished_selected_share_requires_explicit_reselection() {
        let db = crate::db::Db::open_memory().unwrap();
        db.with(|conn| {
            let mut env = environment();
            let env_id = store::insert_environment(conn, &env, 1)?;
            env.id = env_id;
            let plan = plan_with(vec![
                card("codex_oauth", "share-a"),
                card("codex_oauth", "share-b"),
            ]);
            apply_import(conn, &env, &plan, "token", 2)?;
            let cards = store::list_share_cards_for_environment(conn, env_id)?;
            let provider = store::list_providers(conn)?
                .into_iter()
                .find(|p| p.provider_type == "codex_oauth")
                .unwrap();
            select_share_card(
                conn,
                cards.iter().find(|c| c.share_id == "share-a").unwrap(),
                3,
            )?;

            // share-a vanishes while share-b survives: the survivor requires explicit selection.
            let report = apply_import(
                conn,
                &env,
                &plan_with(vec![card("codex_oauth", "share-b")]),
                "token",
                4,
            )?;
            assert_eq!(report.cards_retired, 1);
            assert_eq!(report.targets_auto_switched, 0);
            assert_eq!(report.targets_cleared, 1);
            assert!(store::get_target_by_pair(conn, provider.id, env_id)?.is_none());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn manual_target_with_unrelated_share_is_never_touched() {
        let db = crate::db::Db::open_memory().unwrap();
        db.with(|conn| {
            let mut env = environment();
            let env_id = store::insert_environment(conn, &env, 1)?;
            env.id = env_id;
            let provider = codex_provider();
            let provider_id = store::insert_provider(conn, &provider, 1)?;
            let manual = Target {
                id: 0,
                provider_id,
                environment_id: env_id,
                base_url: "https://manual.example".into(),
                api_key: String::new(),
                share_id: "manual-share".into(),
                protocols: vec![Protocol::Responses],
                model_messages: String::new(),
                model_responses: "manual-model".into(),
                model_chat: String::new(),
                model_generate_content: String::new(),
                min_interval_secs: 15,
                last_check_status: String::new(),
                last_check_at: None,
                notes: String::new(),
                updated_at: 0,
            };
            store::insert_target(conn, &manual, 1)?;
            let plan = plan_with(vec![card("codex_oauth", "share-new")]);
            let report = apply_import(conn, &env, &plan, "token", 2)?;
            assert_eq!(report.targets_refreshed, 0);
            let target = store::get_target_by_pair(conn, provider_id, env_id)?.unwrap();
            assert_eq!(target.share_id, "manual-share");
            assert_eq!(target.base_url, "https://manual.example");
            assert_eq!(target.model_responses, "manual-model");
            Ok(())
        })
        .unwrap();
    }
}
