//! HTTP tap: a loopback-only forwarding proxy that records what agents really
//! send and receive (PLAN §6.12). Each attempt gets a random 128-bit token;
//! the agent's base URL renders as `http://127.0.0.1:<port>/<token>` and the
//! tap forwards `/{token}/{*rest}` to the target's real base URL.

use anyhow::{Context, Result};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Method},
    response::Response,
    routing::any,
    Router,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const ERROR_EXCERPT_BYTES: usize = 4096;

#[derive(Clone)]
pub struct TapTarget {
    pub attempt: Option<String>,
    pub base_url: String,
    pub protocol: String,
    pub scenario_result_id: i64,
    pub limited_until: Arc<std::sync::atomic::AtomicI64>,
    pub turn: Arc<std::sync::atomic::AtomicI64>,
    pub secrets: Vec<String>,
}

#[derive(Default)]
struct Registry {
    targets: HashMap<String, TapTarget>,
    seq: HashMap<String, i64>,
}

#[derive(Clone)]
pub struct Tap {
    state: Arc<Mutex<Registry>>,

    port: u16,
}

pub struct TapHandle {
    pub port: u16,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl TapHandle {
    pub async fn stop(self) {
        let _ = self.stop.send(());
        if tokio::time::timeout(std::time::Duration::from_secs(1), self.task)
            .await
            .is_err()
        {
            tracing::warn!("Tap drain timeout");
        }
    }
}

fn hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn normalize_base(base: &str) -> String {
    base.trim_end_matches('/').to_string()
}

fn detect_stream_completed(protocol: &str, sse_types: &[String], saw_done: bool) -> bool {
    match protocol {
        "messages" => sse_types.iter().any(|t| t == "message_stop"),
        "responses" => sse_types.iter().any(|t| {
            matches!(
                t.as_str(),
                "response.completed" | "response.incomplete" | "response.failed"
            )
        }),
        "chat" => saw_done,
        _ => saw_done || sse_types.iter().any(|t| t.contains("finish")),
    }
}

/// Parse buffered SSE text: count event types, detect [DONE].
pub fn parse_sse(buffer: &str) -> (Vec<String>, bool) {
    let mut types = Vec::new();
    let mut saw_done = false;
    for line in buffer.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            types.push(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let data = rest.trim();
            if data == "[DONE]" {
                saw_done = true;
            } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
                if let Some(t) = v.get("type").and_then(|t| t.as_str()) {
                    types.push(t.to_string());
                }
            }
        }
    }
    (types, saw_done)
}

impl Tap {
    /// Bind a tap listener on a random loopback port and spawn its server.
    pub async fn start(db: Arc<crate::db::Db>) -> Result<(Self, TapHandle)> {
        let state: Arc<Mutex<Registry>> = Arc::new(Mutex::new(Registry::default()));
        let app_state = TapState {
            registry: state.clone(),
            db: db.clone(),
        };
        let router = Router::new()
            .route("/{token}/{*rest}", any(forward))
            .with_state(app_state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        Ok((
            Tap { state, port },
            TapHandle {
                port,
                stop: tx,
                task,
            },
        ))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Register an attempt. Returns the token to embed in the rendered base URL.
    pub async fn register(&self, mut target: TapTarget) -> String {
        use rand::RngCore;
        let mut bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        let token = hex::encode(bytes);
        let mut registry = self.state.lock().await;
        target.secrets.push(token.clone());
        registry.targets.insert(token.clone(), target);
        token
    }

    /// Drop one registration after its scenario finishes.
    pub async fn unregister(&self, token: &str) {
        let mut registry = self.state.lock().await;
        registry.targets.remove(token);
        registry.seq.remove(token);
    }

    /// Drop every registration (attempt over).
    pub async fn clear(&self) {
        *self.state.lock().await = Registry::default();
    }
}

#[derive(Clone)]
struct TapState {
    registry: Arc<Mutex<Registry>>,
    db: Arc<crate::db::Db>,
}

pub(super) fn retry_deadline(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return i64::try_from(seconds)
            .ok()?
            .checked_mul(1000)?
            .checked_add(crate::util::now_millis());
    }
    chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|date| date.timestamp_millis().max(1))
}

async fn forward(
    State(state): State<TapState>,
    Path((token, rest)): Path<(String, String)>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // Codex selects the native manifest with client_version. Keep the
    // original query on the outbound request, never in persisted paths.
    match forward_inner(state, token, rest, query, method, headers, body).await {
        Ok(resp) => resp,
        Err(_) => Response::builder()
            .status(502)
            .body(Body::from("tap forward error"))
            .unwrap(),
    }
}

async fn forward_inner(
    state: TapState,
    token: String,
    rest: String,
    query: Option<String>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let (target, seq) = {
        let mut registry = state.registry.lock().await;
        let target = registry
            .targets
            .get(&token)
            .cloned()
            .context("unknown tap token")?;
        let seq = registry.seq.entry(token).or_default();
        *seq += 1;
        (target, *seq)
    };

    // WebSocket upgrades get a 501 so agents fall back to HTTP (§6.12).
    let turn = target.turn.load(std::sync::atomic::Ordering::SeqCst);
    if headers
        .get("upgrade")
        .map(|v| v.to_str().unwrap_or("").eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
    {
        return Ok(Response::builder().status(501).body(Body::empty())?);
    }

    let started = crate::util::now_millis();
    let body_bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .context("read request body")?;
    let req_bytes = body_bytes.len() as i64;

    let mut url = reqwest::Url::parse(&format!("{}/{}", normalize_base(&target.base_url), rest))?;
    url.set_query(query.as_deref());
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(300))
        .build()?;
    let mut req = client.request(
        reqwest::Method::from_bytes(method.as_str().as_bytes())?,
        url,
    );
    for (name, value) in headers.iter() {
        if !hop_by_hop(name.as_str()) {
            req = req.header(name.as_str(), value.as_bytes());
        }
    }
    let request_model = serde_json::from_slice::<serde_json::Value>(&body_bytes)
        .ok()
        .and_then(|v| {
            v.get("model")?.as_str().map(|m| {
                crate::runner::redact::redact_text(m, &target.secrets)
                    .chars()
                    .take(200)
                    .collect::<String>()
            })
        })
        .unwrap_or_default();
    req = req.body(body_bytes);

    let mut upstream = req.send().await.context("upstream send")?;
    let ttfb = crate::util::now_millis() - started;
    let status = upstream.status().as_u16() as i64;
    let resp_headers = upstream.headers().clone();
    if status == 429 {
        let until = resp_headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(retry_deadline)
            .unwrap_or_else(crate::util::now_millis);
        target
            .limited_until
            .fetch_max(until, std::sync::atomic::Ordering::SeqCst);
    }
    let request_id = resp_headers
        .get("x-tokenswitch-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|id| {
            id.len() <= 128 && crate::runner::redact::redact_text(id, &target.secrets) == *id
        })
        .unwrap_or("")
        .to_string();
    let error_code_header = resp_headers
        .get("x-tokenswitch-error-code")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let error_code_header = crate::runner::redact::redact_text(&error_code_header, &target.secrets)
        .chars()
        .take(128)
        .collect::<String>();
    let is_stream = resp_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.contains("text/event-stream"))
        .unwrap_or(false);

    // Buffer the response for analysis; tap trades memory for observability and
    // bodies here are small inference payloads.
    let mut resp_bytes_vec = Vec::new();
    while let Some(chunk) = upstream.chunk().await.context("upstream body")? {
        anyhow::ensure!(
            resp_bytes_vec.len() + chunk.len() <= MAX_BODY_BYTES,
            "response exceeds tap limit"
        );
        resp_bytes_vec.extend_from_slice(&chunk);
    }
    let finished = crate::util::now_millis();
    let resp_bytes = resp_bytes_vec.len() as i64;

    let (sse_json, stream_completed) = if is_stream {
        let text = String::from_utf8_lossy(&resp_bytes_vec);
        let (types, saw_done) = parse_sse(&text);
        let mut counts: HashMap<String, u64> = HashMap::new();
        for t in &types {
            *counts.entry(t.clone()).or_insert(0) += 1;
        }
        (
            serde_json::to_string(&counts).unwrap_or_default(),
            Some(detect_stream_completed(&target.protocol, &types, saw_done)),
        )
    } else {
        (String::new(), None)
    };

    let mut error_excerpt = String::new();
    if !(200..300).contains(&status) {
        let text = String::from_utf8_lossy(&resp_bytes_vec);
        let excerpt: String = crate::runner::redact::redact_text(&text, &target.secrets)
            .chars()
            .take(ERROR_EXCERPT_BYTES)
            .collect();
        error_excerpt = excerpt;
    }

    let path = crate::runner::redact::redact_text(&format!("/{rest}"), &target.secrets);
    let safe_header = |key: &str| {
        resp_headers
            .get(key)
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.len() <= 128)
            .map(|v| crate::runner::redact::redact_text(v, &target.secrets))
    };
    let ingress = safe_header("x-tokenswitch-ingress-request-id");
    let retry = safe_header("retry-after");
    let turn_id = target.attempt.map(|a| format!("{a}-{turn}"));

    let db = state.db.clone();
    let sid = target.scenario_result_id;
    let row = (
        sid,
        turn,
        seq,
        method.as_str().to_string(),
        path,
        status,
        request_model,
        is_stream as i64,
        stream_completed.map(|b| b as i64),
        sse_json,
        error_code_header,
        error_excerpt,
        request_id,
        ttfb,
        finished - started,
        req_bytes,
        resp_bytes,
        started,
    );
    tokio::task::spawn_blocking(move || {
        db.with(|conn| {
            conn.execute(
                "INSERT INTO http_exchanges (scenario_result_id, turn, seq, method, path, status,
                   request_model, is_stream, stream_completed, sse_events, error_code, error_excerpt,
                   request_id, ttfb_ms, duration_ms, req_bytes, resp_bytes, started_at,turn_id,ingress_id,retry_after)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
                rusqlite::params![
                    row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9,
                    row.10, row.11, row.12, row.13, row.14, row.15, row.16, row.17,turn_id,ingress,retry
                ],
            )?;
            Ok(())
        })
    }).await.context("join Tap evidence writer")??;

    // Rebuild the upstream response for the agent.
    let mut builder = Response::builder().status(status as u16);
    for (name, value) in resp_headers.iter() {
        if !hop_by_hop(name.as_str()) {
            builder = builder.header(name.as_str(), value.as_bytes());
        }
    }
    Ok(builder.body(Body::from(resp_bytes_vec))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_counting() {
        let text = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let (types, done) = parse_sse(text);
        assert!(types.contains(&"message_stop".to_string()));
        assert!(!done);
        assert!(detect_stream_completed("messages", &types, done));
    }

    #[test]
    fn chat_done_detection() {
        let text = "data: {\"choices\":[]}\n\ndata: [DONE]\n\n";
        let (_types, done) = parse_sse(text);
        assert!(done);
    }

    #[test]
    fn responses_terminal() {
        let types = vec!["response.completed".to_string()];
        assert!(detect_stream_completed("responses", &types, false));
        let bad = vec!["response.output_text.delta".to_string()];
        assert!(!detect_stream_completed("responses", &bad, false));
    }

    #[tokio::test]
    async fn registers_and_clears() {
        let db = Arc::new(crate::db::Db::open_memory().unwrap());
        let (tap, _handle) = Tap::start(db).await.unwrap();
        assert!(tap.port() > 0);
        let token = tap
            .register(TapTarget {
                attempt: None,
                base_url: "https://example.com".into(),
                protocol: "chat".into(),
                scenario_result_id: 1,
                limited_until: Default::default(),
                turn: Arc::new(1.into()),
                secrets: vec![],
            })
            .await;
        assert_eq!(token.len(), 32);
        tap.clear().await;
    }

    #[tokio::test]
    async fn end_to_end_forward_and_record() {
        // Fake upstream: returns an SSE stream with a chat-style [DONE].
        async fn sse_handler(axum::extract::RawQuery(query): axum::extract::RawQuery) -> Response {
            assert_eq!(
                query.as_deref(),
                Some("client_version=0.169.0&expectedShareId=test")
            );
            Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .header("x-tokenswitch-request-id", "req-test-1")
                .body(Body::from("data: {\"choices\":[]}\n\ndata: [DONE]\n\n"))
                .unwrap()
        }
        let upstream =
            Router::new().route("/v1/chat/completions", axum::routing::post(sse_handler));
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = upstream_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(upstream_listener, upstream).await;
        });

        let db = Arc::new(crate::db::Db::open_memory().unwrap());
        // scenario_results row needs cell_results + parents for the FK chain.
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO environments (slug, name, created_at, updated_at) VALUES ('e', 'e', 0, 0);
                 INSERT INTO agents (key, name, client_family, protocol, binary_path, args_template, output_format, created_at, updated_at)
                   VALUES ('a', 'a', 'cf', 'chat', '/bin/true', '', 'text', 0, 0);
                 INSERT INTO providers (key, name, created_at, updated_at) VALUES ('p', 'p', 0, 0);
                 INSERT INTO targets (provider_id, environment_id, updated_at) VALUES (1, 1, 0);
                 INSERT INTO runs (environment_id, scope, scenarios, trigger, status, created_at) VALUES (1, '', '', 'manual', 'running', 0);
                 INSERT INTO cell_results (run_id, environment_id, agent_id, provider_id, status, created_at)
                   VALUES (1, 1, 1, 1, 'running', 0);
                 INSERT INTO scenario_results (cell_result_id, scenario, status, created_at) VALUES (1, 'basic', 'running', 0);",
            )?;
            Ok(())
        })
        .unwrap();

        let (tap, _handle) = Tap::start(db.clone()).await.unwrap();
        let token = tap
            .register(TapTarget {
                attempt: None,
                base_url: format!("http://127.0.0.1:{upstream_port}"),
                protocol: "chat".into(),
                scenario_result_id: 1,
                limited_until: Default::default(),
                turn: Arc::new(1.into()),
                secrets: vec![],
            })
            .await;

        let client = reqwest::Client::new();
        let resp = client
            .post(format!("http://127.0.0.1:{}/{token}/v1/chat/completions?client_version=0.169.0&expectedShareId=test", tap.port()))
            .header("authorization", "Bearer ccsk_test")
            .json(&serde_json::json!({"model": "m", "stream": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert!(body.contains("[DONE]"));

        // The insert happens in spawn_blocking; give it a moment.
        for _ in 0..50 {
            let count: i64 = db
                .with(|conn| {
                    Ok(conn.query_row("SELECT COUNT(*) FROM http_exchanges", [], |r| r.get(0))?)
                })
                .unwrap();
            if count == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let (path, status, stream_done, req_id, sse): (String, i64, i64, String, String) = db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT path, status, stream_completed, request_id, sse_events FROM http_exchanges WHERE scenario_result_id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?)
            })
            .unwrap();
        assert_eq!(path, "/v1/chat/completions");
        assert_eq!(status, 200);
        assert_eq!(stream_done, 1);
        assert_eq!(req_id, "req-test-1");
        assert!(sse.contains("data") || sse.contains("{"));
        tap.unregister(&token).await;
        let state = tap.state.lock().await;
        assert!(state.targets.is_empty() && state.seq.is_empty());
    }
}
