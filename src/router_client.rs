//! TokenSwitch Router control-plane client used by environment auto-discovery.
//!
//! The Router authenticates password logins as Ed25519-signed requests from a
//! registered auth device. This module owns only the wire protocol; database
//! storage and import planning live in `router_import` and the web handler.

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ed25519_dalek::{Signer, SigningKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const PROTOCOL_EPOCH: &str = "namespace-flat-1";
pub const DEVICE_KIND: &str = "service";
pub const DEVICE_PLATFORM: &str = "tokenswitch-validator";

#[derive(Clone)]
pub struct DeviceIdentity {
    signing_key: SigningKey,
}

impl DeviceIdentity {
    pub fn generate() -> Self {
        let mut secret = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut secret);
        Self {
            signing_key: SigningKey::from_bytes(&secret),
        }
    }

    pub fn from_secret_base64(encoded: &str) -> Result<Self> {
        let bytes = B64.decode(encoded.trim()).context("decode device secret")?;
        let secret: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("device secret must decode to 32 bytes"))?;
        Ok(Self {
            signing_key: SigningKey::from_bytes(&secret),
        })
    }

    pub fn secret_base64(&self) -> String {
        B64.encode(self.signing_key.to_bytes())
    }

    pub fn public_key_base64(&self) -> String {
        B64.encode(self.signing_key.verifying_key().to_bytes())
    }

    fn sign_base64(&self, payload: &str) -> String {
        B64.encode(self.signing_key.sign(payload.as_bytes()).to_bytes())
    }
}

pub fn registration_payload(
    public_key: &str,
    kind: &str,
    platform: &str,
    app_version: &str,
    instance_nonce: &str,
    timestamp_ms: i64,
) -> String {
    format!(
        "{PROTOCOL_EPOCH}\nregister_auth_device\n{public_key}\n{kind}\n{platform}\n{app_version}\n{instance_nonce}\n{timestamp_ms}"
    )
}

pub fn password_login_payload(
    auth_device_id: &str,
    payload_json: &str,
    timestamp_ms: i64,
    nonce: &str,
) -> String {
    format!(
        "{PROTOCOL_EPOCH}\n{auth_device_id}\nauth_password_login\n{payload_json}\n{timestamp_ms}\n{nonce}"
    )
}

#[derive(Clone, Debug)]
pub struct LoginTokens {
    pub access_token: String,
    pub refresh_token: String,
}

#[derive(Clone)]
pub struct RouterClient {
    base_url: String,
    http: reqwest::Client,
}

impl RouterClient {
    pub fn new(base_url: &str) -> Result<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');
        let parsed = reqwest::Url::parse(trimmed).context("parse router URL")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("router URL must use http:// or https://");
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(8))
            .user_agent(concat!("tokenswitch-validator/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("build router HTTP client")?;
        Ok(Self {
            base_url: trimmed.to_string(),
            http,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    pub async fn register_device(&self, identity: &DeviceIdentity) -> Result<String> {
        let timestamp_ms = crate::util::now_millis();
        let instance_nonce = uuid::Uuid::new_v4().to_string();
        let public_key = identity.public_key_base64();
        let app_version = env!("CARGO_PKG_VERSION");
        let payload = registration_payload(
            &public_key,
            DEVICE_KIND,
            DEVICE_PLATFORM,
            app_version,
            &instance_nonce,
            timestamp_ms,
        );
        let body = RegisterAuthDeviceRequest {
            protocol_epoch: PROTOCOL_EPOCH,
            public_key: &public_key,
            kind: DEVICE_KIND,
            platform: DEVICE_PLATFORM,
            app_version,
            instance_nonce: &instance_nonce,
            timestamp_ms,
            signature: &identity.sign_base64(&payload),
        };
        let response: RegisterAuthDeviceResponse = send_json(
            self.http
                .post(self.url("/v1/auth/devices/register"))
                .json(&body),
        )
        .await
        .context("register Router auth device")?;
        Ok(response.auth_device_id)
    }

    /// Log in with a Router password. The password exists only inside this
    /// request and is never persisted by the validator.
    pub async fn password_login(
        &self,
        identity: &DeviceIdentity,
        auth_device_id: &str,
        email: &str,
        password: &str,
    ) -> Result<LoginTokens> {
        let email = normalize_email(email);
        let timestamp_ms = crate::util::now_millis();
        let nonce = uuid::Uuid::new_v4().to_string();
        let payload_json = serde_json::json!({"email": email, "password": password}).to_string();
        let payload = password_login_payload(auth_device_id, &payload_json, timestamp_ms, &nonce);
        let body = PasswordLoginRequest {
            email: &email,
            password,
            auth_device_id,
            timestamp_ms,
            nonce: &nonce,
            signature: &identity.sign_base64(&payload),
        };
        let response: LoginResponse = send_json(
            self.http
                .post(self.url("/v1/auth/password/login"))
                .json(&body),
        )
        .await
        .context("Router password login")?;
        login_tokens(response, "login")
    }

    /// Rotate a long-lived Router refresh session. The replacement refresh
    /// token must be persisted immediately: the old one is revoked by this call.
    pub async fn refresh_session(&self, refresh_token: &str) -> Result<LoginTokens> {
        let body = RefreshSessionRequest { refresh_token };
        let response: LoginResponse = send_json(
            self.http
                .post(self.url("/v1/auth/session/refresh"))
                .json(&body),
        )
        .await
        .context("refresh Router session")?;
        login_tokens(response, "refresh")
    }

    /// Read the default user API token. Older Routers may not have retained
    /// plaintext for the existing token; in that case reset it once and use the
    /// new plaintext token.
    pub async fn get_or_reset_api_token(&self, access_token: &str) -> Result<String> {
        let response: UserApiTokenResponse = send_json(
            self.http
                .get(self.url("/v1/me/api-token"))
                .bearer_auth(access_token),
        )
        .await
        .context("read Router user API token")?;
        if let Some(token) = response.api_token.filter(|token| !token.trim().is_empty()) {
            return Ok(token);
        }
        let reset: UserApiTokenResetResponse = send_json(
            self.http
                .post(self.url("/v1/me/api-token/reset"))
                .bearer_auth(access_token),
        )
        .await
        .context("reset Router user API token")?;
        if reset.api_token.trim().is_empty() {
            bail!("Router API token reset returned an empty token");
        }
        Ok(reset.api_token)
    }

    pub async fn list_shares(&self, access_token: &str) -> Result<Vec<UserShareView>> {
        let response: UserSharesResponse = send_json(
            self.http
                .get(self.url("/v1/me/shares"))
                .bearer_auth(access_token),
        )
        .await
        .context("list Router shares")?;
        Ok(response.shares)
    }

    pub async fn model_routing(&self, access_token: &str) -> Result<Vec<ModelRoutingShareView>> {
        let response: UserModelRoutingResponse = send_json(
            self.http
                .get(self.url("/v1/me/model-routing"))
                .bearer_auth(access_token),
        )
        .await
        .context("read Router model routing")?;
        Ok(response.eligible_shares)
    }
}

async fn send_json<T>(request: reqwest::RequestBuilder) -> Result<T>
where
    T: for<'de> Deserialize<'de>,
{
    let response = request.send().await.context("send Router request")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let excerpt = body.chars().take(500).collect::<String>();
        bail!("Router returned HTTP {status}: {excerpt}");
    }
    response.json().await.context("decode Router JSON response")
}

fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

fn login_tokens(response: LoginResponse, action: &str) -> Result<LoginTokens> {
    if response.access_token.trim().is_empty() {
        bail!("Router {action} response did not contain accessToken");
    }
    if response.refresh_token.trim().is_empty() {
        bail!("Router {action} response did not contain refreshToken");
    }
    Ok(LoginTokens {
        access_token: response.access_token,
        refresh_token: response.refresh_token,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RefreshSessionRequest<'a> {
    refresh_token: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RegisterAuthDeviceRequest<'a> {
    protocol_epoch: &'a str,
    public_key: &'a str,
    kind: &'a str,
    platform: &'a str,
    app_version: &'a str,
    instance_nonce: &'a str,
    timestamp_ms: i64,
    signature: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterAuthDeviceResponse {
    auth_device_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PasswordLoginRequest<'a> {
    email: &'a str,
    password: &'a str,
    auth_device_id: &'a str,
    timestamp_ms: i64,
    nonce: &'a str,
    signature: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginResponse {
    access_token: String,
    refresh_token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserApiTokenResponse {
    #[serde(default)]
    api_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserApiTokenResetResponse {
    api_token: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserShareView {
    pub share_id: String,
    pub share_name: String,
    #[serde(default)]
    pub can_invoke: bool,
    #[serde(default)]
    pub tunnel_url: String,
    #[serde(default)]
    pub share_status: String,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub is_online: bool,
    // Lifecycle/usage metadata enriching the cards. Everything is defaulted so
    // older Routers without these fields still deserialize.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub subdomain: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub free_access: bool,
    #[serde(default)]
    pub app_type: String,
    #[serde(default)]
    pub token_limit: i64,
    #[serde(default)]
    pub parallel_limit: i64,
    #[serde(default)]
    pub tokens_used: i64,
    #[serde(default)]
    pub requests_count: i64,
    #[serde(default)]
    pub active_requests: i64,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserSharesResponse {
    #[serde(default)]
    shares: Vec<UserShareView>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareUpstreamModel {
    #[serde(default)]
    pub slot: String,
    #[serde(default)]
    pub actual_model: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareCapability {
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub provider_type: Option<String>,
    #[serde(default)]
    pub models: Vec<ShareUpstreamModel>,
    #[serde(default)]
    pub model_policy: Option<ShareModelPolicyView>,
    /// Canonical probe health for this capability. The Router only populates
    /// it when the evidence fingerprint matches the share's *current*
    /// configuration, so `model` is the probe model of the live setup.
    #[serde(default)]
    pub model_health_status: Option<ShareModelHealthStatusView>,
    /// Same, corrected with fresh request evidence. Prefer this one.
    #[serde(default)]
    pub live_model_health_status: Option<ShareModelHealthStatusView>,
}

/// Only the probe model matters to the validator; health state machine
/// details stay Router-side.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareModelHealthStatusView {
    #[serde(default)]
    pub model: Option<String>,
}

/// Only the mode matters to the validator; the rest of the policy is Router
/// internal detail and simply not deserialized.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareModelPolicyView {
    #[serde(default)]
    pub mode: String,
}

/// Share-level provider identity projected by the Router's frozen catalog.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderIdentityView {
    #[serde(default)]
    pub family_id: Option<String>,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub icon_color: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRoutingShareView {
    pub share_id: String,
    #[serde(default)]
    pub share_name: String,
    #[serde(default)]
    pub direct_api_url: String,
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub is_online: bool,
    #[serde(default)]
    pub app_capabilities: Vec<ShareCapability>,
    #[serde(default)]
    pub provider_identity: ProviderIdentityView,
    #[serde(default)]
    pub subdomain: String,
    /// `owner` / `shared` / `free` on current Routers; empty on older ones.
    #[serde(default)]
    pub access: String,
    #[serde(default)]
    pub free_access: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserModelRoutingResponse {
    #[serde(default)]
    eligible_shares: Vec<ModelRoutingShareView>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    fn verify(identity: &DeviceIdentity, payload: &str, signature_b64: &str) -> bool {
        let key =
            VerifyingKey::from_bytes(&identity.signing_key.verifying_key().to_bytes()).unwrap();
        let sig_bytes: [u8; 64] = B64.decode(signature_b64).unwrap().try_into().unwrap();
        key.verify(payload.as_bytes(), &Signature::from_bytes(&sig_bytes))
            .is_ok()
    }

    #[test]
    fn device_secret_roundtrip() {
        let identity = DeviceIdentity::generate();
        let restored = DeviceIdentity::from_secret_base64(&identity.secret_base64()).unwrap();
        assert_eq!(identity.public_key_base64(), restored.public_key_base64());
    }

    #[test]
    fn registration_payload_matches_router_wire_format() {
        let payload = registration_payload(
            "pk",
            "service",
            "tokenswitch-validator",
            "0.1.0",
            "nonce-1",
            42,
        );
        assert_eq!(
            payload,
            "namespace-flat-1\nregister_auth_device\npk\nservice\ntokenswitch-validator\n0.1.0\nnonce-1\n42"
        );
    }

    #[test]
    fn password_login_payload_matches_router_wire_format() {
        let payload = password_login_payload(
            "device-id",
            "{\"email\":\"a\",\"password\":\"b\"}",
            42,
            "nonce-1",
        );
        assert_eq!(
            payload,
            "namespace-flat-1\ndevice-id\nauth_password_login\n{\"email\":\"a\",\"password\":\"b\"}\n42\nnonce-1"
        );
    }

    #[test]
    fn signatures_verify_with_public_key() {
        let identity = DeviceIdentity::generate();
        let payload = password_login_payload("device", "{}", 1, "nonce");
        let signature = identity.sign_base64(&payload);
        assert!(verify(&identity, &payload, &signature));
    }

    #[test]
    fn share_deserialization_uses_camel_case() {
        let share: UserShareView = serde_json::from_str(
            r#"{"shareId":"s1","shareName":"Share","canInvoke":true,"tunnelUrl":"https://s.example","appType":"codex","shareStatus":"active","isOnline":true}"#,
        )
        .unwrap();
        assert_eq!(share.share_id, "s1");
        assert!(share.can_invoke);
        assert_eq!(share.tunnel_url, "https://s.example");
    }
    use axum::{
        extract::State,
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    type Devices = Arc<Mutex<HashMap<String, String>>>;

    fn verify_signature(public_key_b64: &str, payload: &str, signature_b64: &str) -> bool {
        let key_bytes = B64.decode(public_key_b64).unwrap();
        let key_array: [u8; 32] = key_bytes.try_into().unwrap();
        let key = VerifyingKey::from_bytes(&key_array).unwrap();
        let sig_bytes: [u8; 64] = B64.decode(signature_b64).unwrap().try_into().unwrap();
        key.verify(payload.as_bytes(), &Signature::from_bytes(&sig_bytes))
            .is_ok()
    }

    async fn mock_register(State(devices): State<Devices>, Json(body): Json<Value>) -> Json<Value> {
        let public_key = body["publicKey"].as_str().unwrap();
        let payload = registration_payload(
            public_key,
            body["kind"].as_str().unwrap(),
            body["platform"].as_str().unwrap(),
            body["appVersion"].as_str().unwrap(),
            body["instanceNonce"].as_str().unwrap(),
            body["timestampMs"].as_i64().unwrap(),
        );
        assert_eq!(body["protocolEpoch"], PROTOCOL_EPOCH);
        assert_eq!(body["kind"], "service");
        assert!(verify_signature(
            public_key,
            &payload,
            body["signature"].as_str().unwrap()
        ));
        let id = "device-test".to_string();
        devices
            .lock()
            .unwrap()
            .insert(id.clone(), public_key.to_string());
        Json(json!({"authDeviceId": id}))
    }

    async fn mock_login(State(devices): State<Devices>, Json(body): Json<Value>) -> Json<Value> {
        assert_eq!(body["email"], "admin@example.com");
        assert_eq!(body["password"], "correct horse");
        let device_id = body["authDeviceId"].as_str().unwrap();
        let public_key = devices.lock().unwrap().get(device_id).cloned().unwrap();
        let signed_json =
            serde_json::json!({"email":"admin@example.com","password":"correct horse"}).to_string();
        assert_eq!(
            signed_json,
            "{\"email\":\"admin@example.com\",\"password\":\"correct horse\"}"
        );
        let payload = password_login_payload(
            device_id,
            &signed_json,
            body["timestampMs"].as_i64().unwrap(),
            body["nonce"].as_str().unwrap(),
        );
        assert!(verify_signature(
            &public_key,
            &payload,
            body["signature"].as_str().unwrap()
        ));
        Json(json!({"accessToken":"access-test","refreshToken":"refresh-test"}))
    }

    async fn mock_api_token(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer access-test");
        Json(json!({"apiToken":"user-api-token"}))
    }

    async fn mock_shares(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer access-test");
        Json(json!({"shares":[{
            "shareId":"share-a",
            "shareName":"Share A",
            "canInvoke":true,
            "tunnelUrl":"https://share-a.example.com",
            "appType":"codex",
            "shareStatus":"active",
            "isOnline":true
        }]}))
    }

    async fn mock_routing(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer access-test");
        Json(json!({"eligibleShares":[{
            "shareId":"share-a",
            "shareName":"Share A",
            "subdomain":"share-a",
            "directApiUrl":"https://share-a.example.com",
            "access":"owner",
            "freeAccess":false,
            "apps":["codex"],
            "isOnline":true,
            "appCapabilities":[{
                "app":"codex",
                "providerName":"Codex",
                "providerType":"codex_oauth",
                "models":[{"slot":"alias-model","actualModel":"upstream-model"}]
            }]
        }]}))
    }

    #[tokio::test]
    async fn client_performs_signed_registration_login_and_reads_resources() {
        let devices: Devices = Arc::new(Mutex::new(HashMap::new()));
        let app = Router::new()
            .route("/v1/auth/devices/register", post(mock_register))
            .route("/v1/auth/password/login", post(mock_login))
            .route("/v1/me/api-token", get(mock_api_token))
            .route("/v1/me/shares", get(mock_shares))
            .route("/v1/me/model-routing", get(mock_routing))
            .with_state(devices);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = RouterClient::new(&format!("http://{addr}")).unwrap();
        let identity = DeviceIdentity::generate();
        let device_id = client.register_device(&identity).await.unwrap();
        assert_eq!(device_id, "device-test");
        let access = client
            .password_login(&identity, &device_id, "Admin@Example.COM", "correct horse")
            .await
            .unwrap();
        assert_eq!(access.access_token, "access-test");
        assert_eq!(access.refresh_token, "refresh-test");
        assert_eq!(
            client
                .get_or_reset_api_token(&access.access_token)
                .await
                .unwrap(),
            "user-api-token"
        );
        let shares = client.list_shares(&access.access_token).await.unwrap();
        assert_eq!(shares[0].share_id, "share-a");
        let routing = client.model_routing(&access.access_token).await.unwrap();
        assert_eq!(
            routing[0].app_capabilities[0].provider_type.as_deref(),
            Some("codex_oauth")
        );
        server.abort();
    }

    async fn mock_api_token_missing() -> Json<Value> {
        Json(json!({"apiToken":null}))
    }

    async fn mock_api_token_reset(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer access-test");
        Json(json!({"apiToken":"reset-user-token"}))
    }

    #[tokio::test]
    async fn api_token_reset_is_used_when_plaintext_is_unavailable() {
        let app = Router::new()
            .route("/v1/me/api-token", get(mock_api_token_missing))
            .route("/v1/me/api-token/reset", post(mock_api_token_reset));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = RouterClient::new(&format!("http://{addr}")).unwrap();
        assert_eq!(
            client.get_or_reset_api_token("access-test").await.unwrap(),
            "reset-user-token"
        );
        server.abort();
    }
}
