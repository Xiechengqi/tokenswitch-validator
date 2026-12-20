//! Protocol baseline probes (PLAN.md §6.14, step S3.6).
//!
//! The baseline row answers one question: does the target itself speak each
//! protocol it claims to serve? For every protocol of a target, a minimal
//! streaming request (`max_tokens` 16, `"Reply with OK"`) is sent with reqwest
//! and three things are checked: the status code, the response structure, and
//! that the stream terminates cleanly (termination events per §6.12).
//!
//! The attribution contract is the one in §6.14: a passing baseline with a
//! failing agent points at the agent; a failing baseline points at the target
//! or the provider. Baseline results are counted separately and never feed the
//! matrix cell conclusions or the public output.
//!
//! Classification follows the philosophy of §6.8: `fail` is only for definite
//! incompatibilities (protocol-level rejections, malformed or unterminated
//! streams); credentials, quota, redirects and upstream/transient trouble are
//! `error` (inconclusive) so they can be retried and are not reported as
//! incompatibilities.
//!
//! Results are stored in the `protocol_probes` table. The table is not part of
//! migration 0001 yet, so this module carries the DDL ([`SCHEMA_SQL`]) and
//! [`ensure_schema`] creates it idempotently; persistence goes through
//! [`insert_report`]. Every stored detail is redacted with the target key
//! before it leaves the probe (§6.11).

use crate::models::{Environment, Protocol, Target};
use crate::runner::redact::redact_text;
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::time::{Duration, Instant};
use tokio::time::Instant as TokioInstant;

/// The probe prompt fixed by §6.14.
pub const PROBE_PROMPT: &str = "Reply with OK";
/// Token cap fixed by §6.14.
pub const PROBE_MAX_TOKENS: u32 = 16;
/// Maximum response bytes retained for error excerpts, matching the tap budget.
const EXCERPT_BYTES: usize = 4 * 1024;

/// DDL for the probe table. Kept here because migration 0001 predates the
/// table; `ensure_schema` applies it idempotently until a migration owns it.
pub const SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS protocol_probes (
  id               INTEGER PRIMARY KEY,
  environment_id   INTEGER NOT NULL,
  target_id        INTEGER NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
  protocol         TEXT NOT NULL,
  model            TEXT NOT NULL DEFAULT '',
  status           TEXT NOT NULL,            -- pass / fail / error
  reason_code      TEXT NOT NULL DEFAULT '',
  detail           TEXT NOT NULL DEFAULT '', -- short, redacted (§6.11)
  http_status      INTEGER,
  stream_completed INTEGER,                  -- termination event observed
  ttfb_ms          INTEGER,
  duration_ms      INTEGER,
  request_id       TEXT NOT NULL DEFAULT '', -- x-tokenswitch-request-id
  error_code       TEXT NOT NULL DEFAULT '', -- x-tokenswitch-error-code
  created_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_protocol_probes_target
  ON protocol_probes(target_id, protocol, id DESC);
";

/// Outcome of one protocol probe.
///
/// `Error` means inconclusive (auth, quota, redirect, transient upstream or
/// transport trouble); `Fail` is a definite protocol incompatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeStatus {
    Pass,
    Fail,
    Error,
}

impl ProbeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ProbeStatus::Pass => "pass",
            ProbeStatus::Fail => "fail",
            ProbeStatus::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "pass" => ProbeStatus::Pass,
            "fail" => ProbeStatus::Fail,
            _ => ProbeStatus::Error,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProbeStatus::Pass => "通过",
            ProbeStatus::Fail => "失败",
            ProbeStatus::Error => "无法判定",
        }
    }
}

/// One protocol endpoint to probe: the protocol plus the model the target
/// configured for it (§8.3 requires a model per served protocol).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeEndpoint {
    pub protocol: Protocol,
    pub model: String,
}

/// Everything a probe run needs to know about a target. The api key is used
/// for the request and for redaction only; it is never stored or returned.
#[derive(Clone, Debug)]
pub struct ProbeTarget {
    pub base_url: String,
    pub api_key: String,
    pub endpoints: Vec<ProbeEndpoint>,
}

impl ProbeTarget {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        ProbeTarget {
            base_url: base_url.into(),
            api_key: api_key.into(),
            endpoints: Vec::new(),
        }
    }

    pub fn with_endpoints(mut self, endpoints: Vec<ProbeEndpoint>) -> Self {
        self.endpoints = endpoints;
        self
    }

    /// Build the probe context from a configured target row. Mirrors the
    /// matrix rule in §3.2: only protocols the target serves *and* has a model
    /// for can be probed; the effective base URL and key fall back to the
    /// environment defaults exactly like cell execution does.
    pub fn from_target(target: &Target, env: &Environment) -> Self {
        let endpoints = target
            .protocols
            .iter()
            .copied()
            .filter(|protocol| !target.model_for(*protocol).trim().is_empty())
            .map(|protocol| ProbeEndpoint {
                protocol,
                model: target.model_for(protocol).trim().to_string(),
            })
            .collect();
        ProbeTarget {
            base_url: target.effective_base_url(env),
            api_key: target.effective_api_key(env),
            endpoints,
        }
    }
}

/// Timeout budget for probes. The probe request is tiny, so a healthy target
/// answers in a few seconds; the defaults are generous on purpose.
#[derive(Clone, Copy, Debug)]
pub struct ProbeConfig {
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Overall per-probe deadline, covering connect, headers and body.
    pub total_timeout: Duration,
    /// Maximum gap between response-body chunks before the stream counts as stuck.
    pub stream_idle_timeout: Duration,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        ProbeConfig {
            connect_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(45),
            stream_idle_timeout: Duration::from_secs(20),
        }
    }
}

/// Result of one protocol probe. `detail` is short and already redacted.
#[derive(Clone, Debug)]
pub struct ProbeResult {
    pub protocol: Protocol,
    pub model: String,
    pub status: ProbeStatus,
    pub reason_code: String,
    pub detail: String,
    pub http_status: Option<u16>,
    /// The protocol's termination event was observed (§6.12 table).
    pub stream_completed: bool,
    pub ttfb_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub request_id: String,
    pub error_code: String,
    pub started_at: i64,
}

impl ProbeResult {
    fn blank(endpoint: &ProbeEndpoint) -> Self {
        ProbeResult {
            protocol: endpoint.protocol,
            model: endpoint.model.clone(),
            status: ProbeStatus::Error,
            reason_code: String::new(),
            detail: String::new(),
            http_status: None,
            stream_completed: false,
            ttfb_ms: None,
            duration_ms: None,
            request_id: String::new(),
            error_code: String::new(),
            started_at: util::now_millis(),
        }
    }
}

/// Aggregated outcome of probing one target (§6.14 displays `passed/total`).
#[derive(Clone, Debug)]
pub struct ProbeReport {
    pub results: Vec<ProbeResult>,
    pub started_at: i64,
    pub finished_at: i64,
}

impl ProbeReport {
    pub fn total(&self) -> usize {
        self.results.len()
    }

    pub fn passed(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.status == ProbeStatus::Pass)
            .count()
    }

    pub fn failed(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.status == ProbeStatus::Fail)
            .count()
    }

    pub fn errored(&self) -> usize {
        self.results
            .iter()
            .filter(|r| r.status == ProbeStatus::Error)
            .count()
    }

    /// The `passed/total` pair the baseline matrix row displays as `3/3 协议`.
    pub fn passed_of_total(&self) -> (usize, usize) {
        (self.passed(), self.total())
    }
}

/// Build the HTTP client used for probes. Redirects are not followed: a
/// redirect on a probe endpoint means the base URL is misconfigured, and
/// refusing to follow it also guarantees the key is never forwarded to a
/// different host.
pub fn probe_client(config: &ProbeConfig) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(config.connect_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!(
            "tokenswitch-validator/",
            env!("CARGO_PKG_VERSION"),
            " protocol-probe"
        ))
        .build()
        .context("build probe client")
}

/// Run every probe of a target sequentially and return the aggregated report.
///
/// Sequential execution keeps the request shape deterministic and the load on
/// the target minimal; per-probe timeouts come from `config`. The function
/// never fails as a whole: every probe captures its own transport errors.
pub async fn probe_target(target: &ProbeTarget, config: &ProbeConfig) -> ProbeReport {
    let started_at = util::now_millis();
    let mut results = Vec::new();
    match probe_client(config) {
        Ok(client) => {
            for endpoint in &target.endpoints {
                results.push(probe_endpoint(&client, target, endpoint, config).await);
            }
        }
        Err(error) => {
            for endpoint in &target.endpoints {
                let mut result = ProbeResult::blank(endpoint);
                result.reason_code = "connect_failed".to_string();
                result.detail = format!("unable to build HTTP client: {error}");
                results.push(result);
            }
        }
    }
    ProbeReport {
        results,
        started_at,
        finished_at: util::now_millis(),
    }
}

/// Probe one protocol endpoint of a target.
pub async fn probe_endpoint(
    client: &reqwest::Client,
    target: &ProbeTarget,
    endpoint: &ProbeEndpoint,
    config: &ProbeConfig,
) -> ProbeResult {
    let mut result = probe_endpoint_inner(client, target, endpoint, config).await;
    // §6.11: nothing leaves the probe before the key is redacted from it.
    result.detail = redact_text(&result.detail, &[target.api_key.as_str()]);
    result
}

async fn probe_endpoint_inner(
    client: &reqwest::Client,
    target: &ProbeTarget,
    endpoint: &ProbeEndpoint,
    config: &ProbeConfig,
) -> ProbeResult {
    let mut result = ProbeResult::blank(endpoint);

    let base = target.base_url.trim().trim_end_matches('/');
    if base.is_empty() || !(base.starts_with("http://") || base.starts_with("https://")) {
        result.reason_code = "invalid_target".to_string();
        result.detail = "target base URL is empty or not an http(s) URL".to_string();
        return result;
    }
    if base.contains("{{") {
        // §8.2: unified-entry URLs may carry {{agent_key}}. The baseline is
        // agent-less by design, so such a target is not probe-able as-is;
        // resolving the placeholder is the caller's decision.
        result.reason_code = "invalid_target".to_string();
        result.detail = "base URL contains an unresolved template placeholder".to_string();
        return result;
    }
    if target.api_key.trim().is_empty() {
        result.reason_code = "no_api_key".to_string();
        result.detail = "target has no API key".to_string();
        return result;
    }
    if endpoint.model.trim().is_empty() {
        result.reason_code = "no_model".to_string();
        result.detail = "target has no model configured for this protocol".to_string();
        return result;
    }

    let spec = ProbeSpec::build(endpoint.protocol, endpoint.model.trim());
    let url = format!("{}{}", base, spec.path);
    let started = Instant::now();
    let deadline = TokioInstant::now() + config.total_timeout;

    let mut request = client
        .post(&url)
        .header("authorization", format!("Bearer {}", target.api_key.trim()))
        .header("content-type", "application/json")
        .header("accept", "text/event-stream");
    if endpoint.protocol == Protocol::Messages {
        // Same header the connection test adds for messages-only targets (§8.3).
        request = request.header("anthropic-version", "2023-06-01");
    }

    let response = match tokio::time::timeout_at(deadline, request.body(spec.body).send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            result.duration_ms = Some(started.elapsed().as_millis() as i64);
            result.reason_code = if error.is_timeout() {
                "timeout".to_string()
            } else {
                "connect_failed".to_string()
            };
            result.detail = format!("request failed before a response: {error}");
            return result;
        }
        Err(_) => {
            result.duration_ms = Some(started.elapsed().as_millis() as i64);
            result.reason_code = "timeout".to_string();
            result.detail = format!("no response within {}s", config.total_timeout.as_secs());
            return result;
        }
    };

    result.ttfb_ms = Some(started.elapsed().as_millis() as i64);
    let status_code = response.status().as_u16();
    result.http_status = Some(status_code);
    result.request_id = header_str(&response, "x-tokenswitch-request-id");
    result.error_code = header_str(&response, "x-tokenswitch-error-code");
    let is_error_status = !response.status().is_success();

    let mut capture = StreamCapture::new();
    read_body(response, endpoint.protocol, &mut capture, deadline, config).await;
    result.duration_ms = Some(started.elapsed().as_millis() as i64);

    // HTTP status classification comes first (§6.8 row 4): for non-2xx the
    // body is evidence, not a stream to validate.
    if is_error_status {
        let (status, reason) = classify_http_status(status_code);
        result.status = status;
        result.reason_code = reason;
        let mut detail = format!("HTTP {status_code}");
        if !result.error_code.is_empty() {
            detail.push_str(&format!(" ({})", result.error_code));
        }
        let excerpt = capture.excerpt_trimmed();
        if !excerpt.is_empty() {
            detail.push_str(&format!(": {excerpt}"));
        }
        result.detail = detail;
        return result;
    }

    evaluate_stream(endpoint.protocol, &capture, &mut result);
    result
}

fn header_str(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// Read the response body incrementally within the probe deadline. Records
/// bytes, parsed SSE events and how the stream ended (closed, stuck or
/// transport error). Reading stops early once the protocol's termination
/// event is seen, except for generateContent, whose termination per §6.12 is
/// "a chunk with finishReason followed by stream close".
async fn read_body(
    mut response: reqwest::Response,
    protocol: Protocol,
    capture: &mut StreamCapture,
    deadline: TokioInstant,
    config: &ProbeConfig,
) {
    loop {
        let now = TokioInstant::now();
        if now >= deadline {
            capture.timed_out = true;
            return;
        }
        let remaining = deadline.saturating_duration_since(now);
        let budget = remaining.min(config.stream_idle_timeout);
        match tokio::time::timeout(budget, response.chunk()).await {
            Err(_) => {
                capture.timed_out = true;
                return;
            }
            Ok(Err(error)) => {
                capture.read_error = Some(format!("error reading response body: {error}"));
                return;
            }
            Ok(Ok(None)) => {
                capture.closed = true;
                capture.parser.finish();
                capture.events.extend(capture.parser.take_events());
                return;
            }
            Ok(Ok(Some(bytes))) => {
                capture.bytes_seen += bytes.len();
                capture.push_excerpt(&bytes);
                capture.parser.feed(&bytes);
                capture.events.extend(capture.parser.take_events());
                if protocol != Protocol::GenerateContent
                    && stream_termination(protocol, &capture.events).is_some()
                {
                    return;
                }
            }
        }
    }
}

struct StreamCapture {
    bytes_seen: usize,
    excerpt: Vec<u8>,
    events: Vec<SseEvent>,
    parser: SseParser,
    closed: bool,
    timed_out: bool,
    read_error: Option<String>,
}

impl StreamCapture {
    fn new() -> Self {
        StreamCapture {
            bytes_seen: 0,
            excerpt: Vec::new(),
            events: Vec::new(),
            parser: SseParser::new(),
            closed: false,
            timed_out: false,
            read_error: None,
        }
    }

    fn push_excerpt(&mut self, bytes: &[u8]) {
        let remaining = EXCERPT_BYTES.saturating_sub(self.excerpt.len());
        if remaining > 0 {
            let take = remaining.min(bytes.len());
            self.excerpt.extend_from_slice(&bytes[..take]);
        }
    }

    fn excerpt_trimmed(&self) -> String {
        String::from_utf8_lossy(&self.excerpt).trim().to_string()
    }
}

/// Classify a non-2xx status following the §6.8 table. Credential, quota,
/// redirect and upstream-transient statuses are inconclusive (`error`); the
/// rest are definite incompatibilities (`fail`).
fn classify_http_status(code: u16) -> (ProbeStatus, String) {
    match code {
        401 | 403 => (ProbeStatus::Error, "auth".to_string()),
        402 => (ProbeStatus::Error, "billing".to_string()),
        408 => (ProbeStatus::Error, "timeout".to_string()),
        429 => (ProbeStatus::Error, "rate_limited".to_string()),
        502 | 503 | 504 | 520..=529 => (ProbeStatus::Error, "upstream_unavailable".to_string()),
        300..=399 => (ProbeStatus::Error, "redirect".to_string()),
        other => (ProbeStatus::Fail, format!("http_{other}")),
    }
}

/// Evaluate a 2xx response stream and fill in the verdict.
///
/// Pass requires both halves of the §6.14 check: at least one structurally
/// valid event of the protocol, and the protocol's termination event.
fn evaluate_stream(protocol: Protocol, capture: &StreamCapture, result: &mut ProbeResult) {
    // A transport error mid-stream before any termination is inconclusive.
    if let Some(error) = &capture.read_error {
        result.status = ProbeStatus::Error;
        result.reason_code = "read_error".to_string();
        result.detail = error.clone();
        return;
    }

    let termination = stream_termination(protocol, &capture.events);
    result.stream_completed = termination.is_some();
    if protocol == Protocol::GenerateContent {
        // §6.12: finishReason only counts once the stream closes behind it.
        result.stream_completed = termination.is_some() && capture.closed;
    }

    // Protocol-level error events (and their plain-JSON equivalents) are a
    // verdict on their own and take precedence over timing shape: a server
    // that typed its error has demonstrably spoken the protocol.
    if let Some((kind, excerpt)) = stream_error(protocol, capture) {
        let (status, reason) = classify_stream_error(&kind);
        result.status = status;
        result.reason_code = reason;
        result.detail = if excerpt.is_empty() {
            format!("stream error event ({kind})")
        } else {
            format!(
                "stream error event ({kind}): {}",
                util::truncate_chars(&excerpt, 300)
            )
        };
        return;
    }

    if capture.timed_out && !result.stream_completed {
        if capture.bytes_seen == 0 {
            result.status = ProbeStatus::Error;
            result.reason_code = "timeout".to_string();
            result.detail = "response headers received, but no body bytes ever arrived".to_string();
        } else {
            result.status = ProbeStatus::Fail;
            result.reason_code = "stream_unterminated".to_string();
            result.detail = "stream started but no termination event arrived in time".to_string();
        }
        return;
    }

    if capture.bytes_seen == 0 && capture.events.is_empty() {
        result.status = ProbeStatus::Fail;
        result.reason_code = "empty_stream".to_string();
        result.detail = "2xx response with an empty body".to_string();
        return;
    }

    if capture.events.is_empty() {
        // The body is not SSE. Two meaningful shapes: a plain non-streaming
        // protocol response (the server ignored streaming) or garbage.
        match classify_non_stream_body(protocol, &capture.excerpt_trimmed()) {
            NonStreamBody::IgnoredStreaming => {
                result.status = ProbeStatus::Fail;
                result.reason_code = "not_event_stream".to_string();
                result.detail =
                    "2xx response is a valid non-streaming reply, not a stream".to_string();
            }
            NonStreamBody::Chunks(chunks) => {
                // generateContent without alt=sse streams a JSON array; its
                // elements are chunks and are evaluated like SSE payloads.
                evaluate_payload_chunks(&chunks, capture, result);
            }
            NonStreamBody::Malformed => {
                result.status = ProbeStatus::Fail;
                result.reason_code = "malformed_response".to_string();
                result.detail = format!(
                    "response body is neither SSE nor a valid protocol reply: {}",
                    util::truncate_chars(&capture.excerpt_trimmed(), 200)
                );
            }
        }
        return;
    }

    if !has_valid_structure(protocol, &capture.events) {
        result.status = ProbeStatus::Fail;
        result.reason_code = "malformed_response".to_string();
        result.detail = format!(
            "no event matched the {} stream structure",
            protocol.as_str()
        );
        return;
    }

    if !result.stream_completed {
        result.status = ProbeStatus::Fail;
        result.reason_code = "stream_unterminated".to_string();
        result.detail = if termination.is_some() {
            "finishReason seen but the stream did not close".to_string()
        } else {
            format!(
                "stream {} without the {} termination event",
                if capture.closed { "ended" } else { "stopped" },
                termination_hint(protocol)
            )
        };
        return;
    }

    result.status = ProbeStatus::Pass;
    result.reason_code = "ok".to_string();
    result.detail = format!(
        "{} events, terminated with {}",
        capture.events.len(),
        termination.unwrap_or_else(|| termination_hint(protocol).to_string())
    );
}

fn evaluate_payload_chunks(
    chunks: &[serde_json::Value],
    capture: &StreamCapture,
    result: &mut ProbeResult,
) {
    let has_candidates = chunks
        .iter()
        .any(|chunk| chunk.get("candidates").and_then(|c| c.as_array()).is_some());
    let finish = chunks.iter().any(chunk_has_finish_reason);
    if !has_candidates {
        result.status = ProbeStatus::Fail;
        result.reason_code = "malformed_response".to_string();
        result.detail = "JSON array response without candidates chunks".to_string();
        return;
    }
    if !finish || !capture.closed {
        result.status = ProbeStatus::Fail;
        result.reason_code = "stream_unterminated".to_string();
        result.detail = "no chunk with finishReason before the stream closed".to_string();
        return;
    }
    result.stream_completed = true;
    result.status = ProbeStatus::Pass;
    result.reason_code = "ok".to_string();
    result.detail = format!(
        "{} chunks in JSON array stream, finishReason seen",
        chunks.len()
    );
}

fn chunk_has_finish_reason(chunk: &serde_json::Value) -> bool {
    chunk
        .get("candidates")
        .and_then(|c| c.as_array())
        .map(|candidates| {
            candidates
                .iter()
                .any(|candidate| candidate.get("finishReason").is_some())
        })
        .unwrap_or(false)
}

enum NonStreamBody {
    /// A valid non-streaming reply: the server ignored `stream`.
    IgnoredStreaming,
    /// generateContent JSON-array streaming form.
    Chunks(Vec<serde_json::Value>),
    Malformed,
}

fn classify_non_stream_body(protocol: Protocol, body: &str) -> NonStreamBody {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return NonStreamBody::Malformed;
    };
    if protocol == Protocol::GenerateContent {
        if let Some(array) = value.as_array() {
            if !array.is_empty() {
                return NonStreamBody::Chunks(array.clone());
            }
        }
        if value.get("candidates").is_some() {
            return NonStreamBody::IgnoredStreaming;
        }
        return NonStreamBody::Malformed;
    }
    let object_type = value.get("object").and_then(|o| o.as_str()).unwrap_or("");
    let is_plain_reply = match protocol {
        Protocol::Messages => value.get("type").and_then(|t| t.as_str()) == Some("message"),
        Protocol::Responses => {
            object_type == "response"
                || (value.get("output").is_some() && value.get("status").is_some())
        }
        Protocol::Chat => object_type == "chat.completion",
        Protocol::GenerateContent => unreachable!(),
    };
    if is_plain_reply {
        NonStreamBody::IgnoredStreaming
    } else {
        NonStreamBody::Malformed
    }
}

/// The minimal streaming request per protocol (§6.14: `max_tokens` 16,
/// "Reply with OK"), on the paths of §3.2.
struct ProbeSpec {
    path: String,
    body: String,
}

impl ProbeSpec {
    fn build(protocol: Protocol, model: &str) -> Self {
        match protocol {
            Protocol::Messages => ProbeSpec {
                path: "/v1/messages".to_string(),
                body: serde_json::json!({
                    "model": model,
                    "max_tokens": PROBE_MAX_TOKENS,
                    "stream": true,
                    "messages": [{"role": "user", "content": PROBE_PROMPT}],
                })
                .to_string(),
            },
            Protocol::Responses => ProbeSpec {
                path: "/v1/responses".to_string(),
                body: serde_json::json!({
                    "model": model,
                    "input": PROBE_PROMPT,
                    "max_output_tokens": PROBE_MAX_TOKENS,
                    "stream": true,
                })
                .to_string(),
            },
            Protocol::Chat => ProbeSpec {
                path: "/v1/chat/completions".to_string(),
                body: serde_json::json!({
                    "model": model,
                    "max_tokens": PROBE_MAX_TOKENS,
                    "stream": true,
                    "messages": [{"role": "user", "content": PROBE_PROMPT}],
                })
                .to_string(),
            },
            Protocol::GenerateContent => ProbeSpec {
                // alt=sse asks for the SSE streaming form; a plain JSON array
                // answer is still understood as a fallback.
                path: format!("/v1beta/models/{model}:streamGenerateContent?alt=sse"),
                body: serde_json::json!({
                    "contents": [{"role": "user", "parts": [{"text": PROBE_PROMPT}]}],
                    "generationConfig": {"maxOutputTokens": PROBE_MAX_TOKENS},
                })
                .to_string(),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// SSE parsing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct SseEvent {
    event: Option<String>,
    data: String,
}

/// Incremental SSE parser. Feeding raw bytes is safe across chunk boundaries;
/// events complete on blank lines and `finish` flushes a trailing event when
/// the stream closes without one. Lines are decoded lossily because only the
/// event structure is inspected, never the exact content.
struct SseParser {
    pending: Vec<u8>,
    data_lines: Vec<String>,
    event_type: Option<String>,
    events: Vec<SseEvent>,
}

impl SseParser {
    fn new() -> Self {
        SseParser {
            pending: Vec::new(),
            data_lines: Vec::new(),
            event_type: None,
            events: Vec::new(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        while let Some(pos) = self.pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            self.line(line);
        }
    }

    fn finish(&mut self) {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            let line = String::from_utf8_lossy(&rest)
                .trim_end_matches(['\n', '\r'])
                .to_string();
            self.line(&line);
        }
        self.complete_event();
    }

    fn line(&mut self, line: &str) {
        if line.is_empty() {
            self.complete_event();
            return;
        }
        if line.starts_with(':') {
            return; // SSE comment / keepalive
        }
        if let Some(data) = line.strip_prefix("data:") {
            self.data_lines
                .push(data.strip_prefix(' ').unwrap_or(data).to_string());
        } else if let Some(event) = line.strip_prefix("event:") {
            self.event_type = Some(event.trim().to_string());
        }
        // field-less and unknown lines are ignored per the SSE spec
    }

    fn complete_event(&mut self) {
        if self.data_lines.is_empty() {
            self.event_type = None;
            return;
        }
        let data = self.data_lines.join("\n");
        self.events.push(SseEvent {
            event: self.event_type.take(),
            data,
        });
        self.data_lines.clear();
    }

    fn take_events(&mut self) -> Vec<SseEvent> {
        std::mem::take(&mut self.events)
    }
}

fn event_json(event: &SseEvent) -> Option<serde_json::Value> {
    serde_json::from_str(&event.data).ok()
}

fn event_type_of(event: &SseEvent) -> String {
    if let Some(json) = event_json(event) {
        if let Some(t) = json.get("type").and_then(|t| t.as_str()) {
            return t.to_string();
        }
    }
    event.event.clone().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Per-protocol stream validation (termination table from §6.12)
// ---------------------------------------------------------------------------

fn termination_hint(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Messages => "message_stop",
        Protocol::Responses => "response.completed/incomplete/failed",
        Protocol::Chat => "[DONE] or finish_reason",
        Protocol::GenerateContent => "finishReason + close",
    }
}

/// The termination event of a stream, if one was observed. The returned
/// string is only used in detail messages.
fn stream_termination(protocol: Protocol, events: &[SseEvent]) -> Option<String> {
    match protocol {
        Protocol::Messages => events
            .iter()
            .find(|event| event_type_of(event) == "message_stop")
            .map(|_| "message_stop".to_string()),
        Protocol::Responses => events.iter().find_map(|event| {
            let t = event_type_of(event);
            matches!(
                t.as_str(),
                "response.completed" | "response.incomplete" | "response.failed"
            )
            .then_some(t)
        }),
        Protocol::Chat => {
            for event in events {
                if event.data.trim() == "[DONE]" {
                    return Some("[DONE]".to_string());
                }
                if let Some(json) = event_json(event) {
                    let has_finish = json
                        .get("choices")
                        .and_then(|c| c.as_array())
                        .map(|choices| {
                            choices.iter().any(|choice| {
                                choice
                                    .get("finish_reason")
                                    .map(|r| !r.is_null())
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false);
                    if has_finish {
                        return Some("finish_reason".to_string());
                    }
                }
            }
            None
        }
        Protocol::GenerateContent => events.iter().find_map(|event| {
            let json = event_json(event)?;
            chunk_has_finish_reason(&json).then_some("finishReason".to_string())
        }),
    }
}

/// Structural validity: at least one event matches the protocol's shape.
fn has_valid_structure(protocol: Protocol, events: &[SseEvent]) -> bool {
    events.iter().any(|event| match protocol {
        Protocol::Messages => matches!(
            event_type_of(event).as_str(),
            "message_start"
                | "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "message_delta"
                | "message_stop"
                | "ping"
        ),
        Protocol::Responses => event_type_of(event).starts_with("response."),
        Protocol::Chat => {
            if event.data.trim() == "[DONE]" {
                return false;
            }
            event_json(event)
                .map(|json| {
                    json.get("object").and_then(|o| o.as_str()) == Some("chat.completion.chunk")
                        || json.get("choices").and_then(|c| c.as_array()).is_some()
                })
                .unwrap_or(false)
        }
        Protocol::GenerateContent => event_json(event)
            .map(|json| json.get("candidates").and_then(|c| c.as_array()).is_some())
            .unwrap_or(false),
    })
}

/// Detect protocol-level error events, including 200-with-plain-JSON-error
/// bodies. Returns an error kind string (for classification) plus an excerpt.
fn stream_error(protocol: Protocol, capture: &StreamCapture) -> Option<(String, String)> {
    for event in &capture.events {
        let Some(json) = event_json(event) else {
            continue;
        };
        let event_type = event_type_of(event);
        if event_type == "error" {
            let (kind, message) = error_kind_message(&json);
            let kind = if kind.is_empty() {
                "error".to_string()
            } else {
                kind
            };
            return Some((kind, message));
        }
        if protocol == Protocol::Responses && event_type == "response.failed" {
            let (kind, message) = error_kind_message(&json);
            let kind = if kind.is_empty() {
                "response.failed".to_string()
            } else {
                kind
            };
            return Some((kind, message));
        }
        if let Some(error) = json.get("error") {
            // OpenAI-style in-stream `{"error": {...}}` payloads.
            let kind = error
                .get("type")
                .or_else(|| error.get("code"))
                .and_then(|t| t.as_str())
                .unwrap_or("error")
                .to_string();
            let message = error
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();
            return Some((kind, message));
        }
    }
    // Some backends answer 200 + plain JSON error without any SSE framing.
    if capture.events.is_empty() {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&capture.excerpt_trimmed()) {
            if let Some(error) = value.get("error") {
                let kind = error
                    .get("type")
                    .or_else(|| error.get("code"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("error")
                    .to_string();
                let message = error
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("")
                    .to_string();
                return Some((kind, message));
            }
        }
    }
    None
}

fn error_kind_message(json: &serde_json::Value) -> (String, String) {
    let error = json.get("error").cloned().unwrap_or_else(|| json.clone());
    let kind = error
        .get("type")
        .or_else(|| error.get("code"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    let message = error
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    (kind, message)
}

/// Transient/quota error events stay inconclusive; everything else — notably
/// invalid-request rejections of the minimal probe — is a definite failure,
/// because a server that parsed the request well enough to type its error has
/// understood it.
fn classify_stream_error(kind: &str) -> (ProbeStatus, String) {
    let lower = kind.to_ascii_lowercase();
    if lower.contains("rate_limit") || lower.contains("quota") {
        (ProbeStatus::Error, "rate_limited".to_string())
    } else if lower.contains("overloaded") || lower.contains("unavailable") {
        (ProbeStatus::Error, "upstream_unavailable".to_string())
    } else {
        (ProbeStatus::Fail, "error_event".to_string())
    }
}

// ---------------------------------------------------------------------------
// Persistence: protocol_probes
// ---------------------------------------------------------------------------

/// Create the probe table when it does not exist yet. Idempotent by design;
/// once a migration owns the table this becomes a no-op.
pub fn ensure_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA_SQL)
        .context("protocol_probes schema")
}

/// Persist every result of a report. Details were already redacted when the
/// results were produced, so this function writes them verbatim.
pub fn insert_report(
    conn: &Connection,
    environment_id: i64,
    target_id: i64,
    report: &ProbeReport,
) -> Result<usize> {
    let mut inserted = 0;
    for result in &report.results {
        conn.execute(
            "INSERT INTO protocol_probes (
               environment_id, target_id, protocol, model, status, reason_code, detail,
               http_status, stream_completed, ttfb_ms, duration_ms, request_id, error_code,
               created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                environment_id,
                target_id,
                result.protocol.as_str(),
                result.model,
                result.status.as_str(),
                result.reason_code,
                result.detail,
                result.http_status.map(i64::from),
                result.stream_completed as i64,
                result.ttfb_ms,
                result.duration_ms,
                result.request_id,
                result.error_code,
                result.started_at,
            ],
        )?;
        inserted += 1;
    }
    Ok(inserted)
}

/// Latest probe result per protocol for one target. Backs the `3/3 协议`
/// baseline row (§6.14) and the settings refill of protocol checks (§8.3).
pub fn latest_results(conn: &Connection, target_id: i64) -> Result<Vec<ProbeResult>> {
    let mut stmt = conn.prepare(
        "SELECT protocol, model, status, reason_code, detail, http_status, stream_completed,
                ttfb_ms, duration_ms, request_id, error_code, created_at
         FROM protocol_probes p
         WHERE target_id = ?1
           AND id = (SELECT MAX(id) FROM protocol_probes
                     WHERE target_id = p.target_id AND protocol = p.protocol)
         ORDER BY id DESC",
    )?;
    let rows = stmt.query_map([target_id], |row| {
        let protocol: String = row.get(0)?;
        Ok(ProbeResult {
            protocol: Protocol::parse(&protocol).unwrap_or(Protocol::Messages),
            model: row.get(1)?,
            status: ProbeStatus::parse(&row.get::<_, String>(2)?),
            reason_code: row.get(3)?,
            detail: row.get(4)?,
            http_status: row.get::<_, Option<i64>>(5)?.map(|v| v as u16),
            stream_completed: row.get::<_, Option<i64>>(6)? == Some(1),
            ttfb_ms: row.get(7)?,
            duration_ms: row.get(8)?,
            request_id: row.get(9)?,
            error_code: row.get(10)?,
            started_at: row.get(11)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use std::io::ErrorKind;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as AsyncMutex;

    fn fast_config() -> ProbeConfig {
        ProbeConfig {
            connect_timeout: Duration::from_millis(1500),
            total_timeout: Duration::from_millis(2500),
            stream_idle_timeout: Duration::from_millis(900),
        }
    }

    // -----------------------------------------------------------------------
    // Mock upstream: accepts one connection, captures the request, then plays
    // back scripted steps and closes the socket.
    // -----------------------------------------------------------------------

    enum Step {
        Write(String),
        // Keep the connection open far longer than the probe timeout.
        Stall,
    }

    struct Captured {
        head: String,
        body: String,
    }

    struct MockServer {
        base_url: String,
        captured: Arc<AsyncMutex<Option<Captured>>>,
        join: tokio::task::JoinHandle<()>,
    }

    impl MockServer {
        async fn start(steps: Vec<Step>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let captured = Arc::new(AsyncMutex::new(None));
            let captured_task = captured.clone();
            let join = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                // Read the request headers, then the content-length body.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    match socket.read(&mut chunk).await {
                        Ok(0) => panic!("client closed before headers complete"),
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                                break pos + 4;
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                        Err(e) => panic!("read error: {e}"),
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let content_length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while buf.len() < head_end + content_length {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                *captured_task.lock().await = Some(Captured { head, body });

                for step in steps {
                    match step {
                        Step::Write(data) => {
                            if socket.write_all(data.as_bytes()).await.is_err() {
                                return;
                            }
                            let _ = socket.flush().await;
                        }
                        Step::Stall => tokio::time::sleep(Duration::from_secs(30)).await,
                    }
                }
                // dropping the socket ends the response body
            });
            MockServer {
                base_url: format!("http://127.0.0.1:{}", addr.port()),
                captured,
                join,
            }
        }

        async fn captured(&self) -> Captured {
            for _ in 0..100 {
                if let Some(c) = self.captured.lock().await.as_ref() {
                    return Captured {
                        head: c.head.clone(),
                        body: c.body.clone(),
                    };
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("request was never captured");
        }
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn sse_response(events: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-tokenswitch-request-id: req-test-1\r\nconnection: close\r\n\r\n{events}"
        )
    }

    fn status_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn target(server: &MockServer, protocol: Protocol) -> ProbeTarget {
        ProbeTarget::new(&server.base_url, "probe-test-key-1234567890").with_endpoints(vec![
            ProbeEndpoint {
                protocol,
                model: "test-model".to_string(),
            },
        ])
    }

    async fn run_probe(target: &ProbeTarget) -> ProbeReport {
        probe_target(target, &fast_config()).await
    }

    // -- canned streams ------------------------------------------------------

    const MESSAGES_STREAM: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"role\":\"assistant\"}}\n",
        "\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n",
        "\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n",
        "\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n",
        "\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n",
        "\n"
    );

    const CHAT_STREAM: &str = concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n",
        "\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":null}]}\n",
        "\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
        "\n",
        "data: [DONE]\n",
        "\n"
    );

    const RESPONSES_STREAM: &str = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"status\":\"in_progress\"}}\n",
        "\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n",
        "\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\"}}\n",
        "\n"
    );

    const GEMINI_STREAM: &str = concat!(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK\"}]}}]}\n",
        "\n",
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"\"}]},\"finishReason\":\"MAX_TOKENS\"}]}\n",
        "\n"
    );

    // -- messages ------------------------------------------------------------

    #[tokio::test]
    async fn messages_wellformed_stream_passes() {
        let server = MockServer::start(vec![Step::Write(sse_response(MESSAGES_STREAM))]).await;
        let report = run_probe(&target(&server, Protocol::Messages)).await;
        let result = &report.results[0];

        assert_eq!(
            result.status,
            ProbeStatus::Pass,
            "detail: {}",
            result.detail
        );
        assert_eq!(result.reason_code, "ok");
        assert!(result.stream_completed);
        assert_eq!(result.http_status, Some(200));
        assert_eq!(result.request_id, "req-test-1");
        assert!(result.ttfb_ms.is_some());
        assert!(result.duration_ms.is_some());

        let captured = server.captured().await;
        assert!(
            captured.head.starts_with("POST /v1/messages HTTP/1.1"),
            "{}",
            captured.head
        );
        let lower = captured.head.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer probe-test-key-1234567890"));
        assert!(lower.contains("anthropic-version: 2023-06-01"));
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(body["max_tokens"], 16);
        assert_eq!(body["stream"], true);
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["messages"][0]["content"], "Reply with OK");
        server.join.abort();
    }

    #[tokio::test]
    async fn messages_missing_message_stop_is_unterminated() {
        let stream = MESSAGES_STREAM.replace(
            concat!(
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n",
                "\n"
            ),
            "",
        );
        let server = MockServer::start(vec![Step::Write(sse_response(&stream))]).await;
        let report = run_probe(&target(&server, Protocol::Messages)).await;
        let result = &report.results[0];

        assert_eq!(result.status, ProbeStatus::Fail);
        assert_eq!(result.reason_code, "stream_unterminated");
        assert!(!result.stream_completed);
        server.join.abort();
    }

    #[tokio::test]
    async fn messages_invalid_request_error_event_fails() {
        let stream = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n",
            "\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"max_tokens: too small\"}}\n",
            "\n"
        );
        let server = MockServer::start(vec![Step::Write(sse_response(stream))]).await;
        let report = run_probe(&target(&server, Protocol::Messages)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Fail);
        assert_eq!(report.results[0].reason_code, "error_event");
        assert!(report.results[0].detail.contains("invalid_request_error"));
        server.join.abort();
    }

    #[tokio::test]
    async fn messages_overloaded_error_event_is_inconclusive() {
        let stream = concat!(
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n",
            "\n"
        );
        let server = MockServer::start(vec![Step::Write(sse_response(stream))]).await;
        let report = run_probe(&target(&server, Protocol::Messages)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Error);
        assert_eq!(report.results[0].reason_code, "upstream_unavailable");
        server.join.abort();
    }

    // -- chat ----------------------------------------------------------------

    #[tokio::test]
    async fn chat_done_terminates_pass() {
        let server = MockServer::start(vec![Step::Write(sse_response(CHAT_STREAM))]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        let result = &report.results[0];

        assert_eq!(
            result.status,
            ProbeStatus::Pass,
            "detail: {}",
            result.detail
        );
        assert!(result.stream_completed);

        let captured = server.captured().await;
        assert!(captured
            .head
            .starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(!captured
            .head
            .to_ascii_lowercase()
            .contains("anthropic-version"));
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(body["max_tokens"], 16);
        assert_eq!(body["stream"], true);
        server.join.abort();
    }

    #[tokio::test]
    async fn chat_finish_reason_without_done_still_passes() {
        // §6.12: a final chunk with finish_reason is a normal termination too.
        let stream = concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"length\"}]}\n",
            "\n"
        );
        let server = MockServer::start(vec![Step::Write(sse_response(stream))]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Pass);
        server.join.abort();
    }

    #[tokio::test]
    async fn chat_non_streaming_json_reply_is_not_event_stream() {
        let body = "{\"id\":\"c\",\"object\":\"chat.completion\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}";
        let server = MockServer::start(vec![Step::Write(status_response("200 OK", body))]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Fail);
        assert_eq!(report.results[0].reason_code, "not_event_stream");
        server.join.abort();
    }

    // -- responses -----------------------------------------------------------

    #[tokio::test]
    async fn responses_completed_passes() {
        let server = MockServer::start(vec![Step::Write(sse_response(RESPONSES_STREAM))]).await;
        let report = run_probe(&target(&server, Protocol::Responses)).await;
        assert_eq!(
            report.results[0].status,
            ProbeStatus::Pass,
            "{}",
            report.results[0].detail
        );
        assert!(report.results[0].stream_completed);

        let captured = server.captured().await;
        assert!(captured.head.starts_with("POST /v1/responses HTTP/1.1"));
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(body["input"], "Reply with OK");
        assert_eq!(body["max_output_tokens"], 16);
        server.join.abort();
    }

    #[tokio::test]
    async fn responses_incomplete_is_also_a_clean_termination() {
        // §6.12 lists response.incomplete as a normal termination (the 16
        // token cap makes incomplete-with-max_output_tokens a valid answer).
        let stream = RESPONSES_STREAM.replace("response.completed", "response.incomplete");
        let server = MockServer::start(vec![Step::Write(sse_response(&stream))]).await;
        let report = run_probe(&target(&server, Protocol::Responses)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Pass);
        server.join.abort();
    }

    #[tokio::test]
    async fn responses_failed_event_is_error_event() {
        let stream = RESPONSES_STREAM.replace("response.completed", "response.failed");
        let server = MockServer::start(vec![Step::Write(sse_response(&stream))]).await;
        let report = run_probe(&target(&server, Protocol::Responses)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Fail);
        assert_eq!(report.results[0].reason_code, "error_event");
        server.join.abort();
    }

    // -- generateContent -----------------------------------------------------

    #[tokio::test]
    async fn gemini_finish_reason_plus_close_passes() {
        let server = MockServer::start(vec![Step::Write(sse_response(GEMINI_STREAM))]).await;
        let report = run_probe(&target(&server, Protocol::GenerateContent)).await;
        assert_eq!(
            report.results[0].status,
            ProbeStatus::Pass,
            "{}",
            report.results[0].detail
        );

        let captured = server.captured().await;
        assert!(
            captured.head.starts_with(
                "POST /v1beta/models/test-model:streamGenerateContent?alt=sse HTTP/1.1"
            ),
            "{}",
            captured.head
        );
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 16);
        server.join.abort();
    }

    #[tokio::test]
    async fn gemini_json_array_stream_fallback_passes() {
        // streamGenerateContent without SSE framing: a JSON array of chunks.
        let body = concat!(
            "[{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK\"}]}}]},",
            "{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"\"}]},\"finishReason\":\"STOP\"}]}]"
        );
        let server = MockServer::start(vec![Step::Write(status_response("200 OK", body))]).await;
        let report = run_probe(&target(&server, Protocol::GenerateContent)).await;
        assert_eq!(
            report.results[0].status,
            ProbeStatus::Pass,
            "{}",
            report.results[0].detail
        );
        server.join.abort();
    }

    // -- HTTP status classification ------------------------------------------

    #[tokio::test]
    async fn http_statuses_classify_per_judgement_table() {
        for (status_line, want_status, want_reason) in [
            ("401 Unauthorized", ProbeStatus::Error, "auth"),
            ("403 Forbidden", ProbeStatus::Error, "auth"),
            ("402 Payment Required", ProbeStatus::Error, "billing"),
            ("429 Too Many Requests", ProbeStatus::Error, "rate_limited"),
            (
                "503 Service Unavailable",
                ProbeStatus::Error,
                "upstream_unavailable",
            ),
            ("529 Unknown", ProbeStatus::Error, "upstream_unavailable"),
            ("400 Bad Request", ProbeStatus::Fail, "http_400"),
            ("404 Not Found", ProbeStatus::Fail, "http_404"),
            ("422 Unprocessable Entity", ProbeStatus::Fail, "http_422"),
            ("500 Internal Server Error", ProbeStatus::Fail, "http_500"),
        ] {
            let response = status_response(status_line, "{\"error\":{\"message\":\"nope\"}}");
            let server = MockServer::start(vec![Step::Write(response)]).await;
            let report = run_probe(&target(&server, Protocol::Chat)).await;
            let result = &report.results[0];
            assert_eq!(
                (result.status, result.reason_code.as_str()),
                (want_status, want_reason),
                "status line {status_line}"
            );
            server.join.abort();
        }
    }

    #[tokio::test]
    async fn redirect_is_inconclusive_and_not_followed() {
        let response = "HTTP/1.1 302 Found\r\nlocation: http://evil.example/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            .to_string();
        let server = MockServer::start(vec![Step::Write(response)]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Error);
        assert_eq!(report.results[0].reason_code, "redirect");
        server.join.abort();
    }

    #[tokio::test]
    async fn error_body_excerpt_is_redacted() {
        let key = "probe-test-key-1234567890";
        let body = format!("{{\"error\":{{\"message\":\"denied for key {key}\"}}}}");
        let server =
            MockServer::start(vec![Step::Write(status_response("403 Forbidden", &body))]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        let result = &report.results[0];
        assert_eq!(result.reason_code, "auth");
        assert!(
            !result.detail.contains(key),
            "detail leaked key: {}",
            result.detail
        );
        assert!(result.detail.contains("***"));
        server.join.abort();
    }

    // -- stream failure modes -------------------------------------------------

    #[tokio::test]
    async fn stalled_stream_with_bytes_is_unterminated_failure() {
        let mut response = sse_response(concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"O\"},\"finish_reason\":null}]}\n",
            "\n"
        ));
        // trickle the first part, then stall
        let split = response.len() / 2;
        let rest = response.split_off(split);
        let server =
            MockServer::start(vec![Step::Write(response), Step::Write(rest), Step::Stall]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        let result = &report.results[0];
        assert_eq!(result.status, ProbeStatus::Fail);
        assert_eq!(result.reason_code, "stream_unterminated");
        server.join.abort();
    }

    #[tokio::test]
    async fn stalled_stream_without_any_bytes_is_timeout() {
        let head =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
                .to_string();
        let server = MockServer::start(vec![Step::Write(head), Step::Stall]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        let result = &report.results[0];
        assert_eq!(result.status, ProbeStatus::Error);
        assert_eq!(result.reason_code, "timeout");
        server.join.abort();
    }

    #[tokio::test]
    async fn garbage_body_is_malformed() {
        let response = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nthis is not sse at all"
            .to_string();
        let server = MockServer::start(vec![Step::Write(response)]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Fail);
        assert_eq!(report.results[0].reason_code, "malformed_response");
        server.join.abort();
    }

    #[tokio::test]
    async fn empty_200_body_is_empty_stream() {
        let response = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            .to_string();
        let server = MockServer::start(vec![Step::Write(response)]).await;
        let report = run_probe(&target(&server, Protocol::Chat)).await;
        assert_eq!(report.results[0].status, ProbeStatus::Fail);
        assert_eq!(report.results[0].reason_code, "empty_stream");
        server.join.abort();
    }

    #[tokio::test]
    async fn connect_failure_is_inconclusive() {
        // Port 9 (discard) on localhost is not listening in practice.
        let target = ProbeTarget::new("http://127.0.0.1:9", "key-12345678").with_endpoints(vec![
            ProbeEndpoint {
                protocol: Protocol::Chat,
                model: "m".to_string(),
            },
        ]);
        let report = probe_target(&target, &fast_config()).await;
        assert_eq!(report.results[0].status, ProbeStatus::Error);
        assert_eq!(report.results[0].reason_code, "connect_failed");
    }

    #[tokio::test]
    async fn missing_key_or_base_url_fail_fast_without_http() {
        let server = MockServer::start(vec![Step::Write(
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n".to_string(),
        )])
        .await;
        let make_target = target;
        let mut target = make_target(&server, Protocol::Chat);
        target.api_key = String::new();
        let report = probe_target(&target, &fast_config()).await;
        assert_eq!(report.results[0].reason_code, "no_api_key");

        let mut target = make_target(&server, Protocol::Chat);
        target.base_url = String::new();
        let report = probe_target(&target, &fast_config()).await;
        assert_eq!(report.results[0].reason_code, "invalid_target");
        server.join.abort();
    }

    // -- aggregation and target construction ---------------------------------

    #[tokio::test]
    async fn report_counts_passed_of_total() {
        let server = MockServer::start(vec![Step::Write(sse_response(CHAT_STREAM))]).await;
        let target = target(&server, Protocol::Chat);
        let report = run_probe(&target).await;
        assert_eq!(report.passed_of_total(), (1, 1));
        assert_eq!(report.failed(), 0);
        assert_eq!(report.errored(), 0);
        assert!(report.finished_at >= report.started_at);
        server.join.abort();
    }

    #[test]
    fn from_target_only_includes_served_protocols_with_models() {
        let env = Environment {
            id: 1,
            slug: "test".to_string(),
            name: "Test".to_string(),
            router_url: String::new(),
            admin_email: String::new(),
            default_base_url: "https://env-default.example".to_string(),
            default_api_key: "env-key".to_string(),
            read_token: String::new(),
            allow_inference: true,
            public: false,
            public_title: String::new(),
            public_title_en: String::new(),
            revision: 1,
            notes: String::new(),
            sort_order: 0,
        };
        let target = Target {
            id: 1,
            provider_id: 1,
            environment_id: 1,
            base_url: String::new(), // falls back to the environment default
            api_key: String::new(),  // falls back to the environment default
            share_id: String::new(),
            protocols: vec![Protocol::Messages, Protocol::Responses, Protocol::Chat],
            model_messages: "claude-x".to_string(),
            model_responses: String::new(), // served but no model: not probe-able (§3.2)
            model_chat: "gpt-x".to_string(),
            model_generate_content: String::new(),
            min_interval_secs: 15,
            last_check_status: String::new(),
            last_check_at: None,
            notes: String::new(),
            updated_at: 0,
        };
        let probe = ProbeTarget::from_target(&target, &env);
        assert_eq!(probe.base_url, "https://env-default.example");
        assert_eq!(probe.api_key, "env-key");
        assert_eq!(
            probe.endpoints,
            vec![
                ProbeEndpoint {
                    protocol: Protocol::Messages,
                    model: "claude-x".to_string()
                },
                ProbeEndpoint {
                    protocol: Protocol::Chat,
                    model: "gpt-x".to_string()
                },
            ]
        );
    }

    #[test]
    fn from_target_prefers_target_overrides_and_trims_slash() {
        let env = Environment {
            id: 1,
            slug: "test".to_string(),
            name: "Test".to_string(),
            router_url: String::new(),
            admin_email: String::new(),
            default_base_url: "https://env-default.example".to_string(),
            default_api_key: "env-key".to_string(),
            read_token: String::new(),
            allow_inference: true,
            public: false,
            public_title: String::new(),
            public_title_en: String::new(),
            revision: 1,
            notes: String::new(),
            sort_order: 0,
        };
        let target = Target {
            id: 1,
            provider_id: 1,
            environment_id: 1,
            base_url: "https://share.example/".to_string(),
            api_key: "target-key".to_string(),
            share_id: String::new(),
            protocols: vec![Protocol::GenerateContent],
            model_messages: String::new(),
            model_responses: String::new(),
            model_chat: String::new(),
            model_generate_content: "gemini-x".to_string(),
            min_interval_secs: 15,
            last_check_status: String::new(),
            last_check_at: None,
            notes: String::new(),
            updated_at: 0,
        };
        let probe = ProbeTarget::from_target(&target, &env);
        assert_eq!(probe.base_url, "https://share.example");
        assert_eq!(probe.api_key, "target-key");
        assert_eq!(probe.endpoints.len(), 1);
        assert_eq!(probe.endpoints[0].protocol, Protocol::GenerateContent);
    }

    #[test]
    fn probe_status_roundtrips_and_labels() {
        for (status, text) in [
            (ProbeStatus::Pass, "pass"),
            (ProbeStatus::Fail, "fail"),
            (ProbeStatus::Error, "error"),
        ] {
            assert_eq!(status.as_str(), text);
            assert_eq!(ProbeStatus::parse(text), status);
            assert!(!status.label().is_empty());
        }
    }

    // -- SSE parser unit tests ------------------------------------------------

    #[test]
    fn sse_parser_handles_chunk_split_events() {
        let mut parser = SseParser::new();
        let bytes = b"data: {\"type\":\"message_sta";
        parser.feed(bytes);
        assert!(parser.take_events().is_empty());
        parser.feed(b"rt\"}\n\ndata: [DONE]\n\n");
        let events = parser.take_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"type\":\"message_start\"}");
        assert_eq!(events[1].data, "[DONE]");
    }

    #[test]
    fn sse_parser_multiline_data_and_comments() {
        let mut parser = SseParser::new();
        parser.feed(b": keepalive\n");
        parser.feed(b"data: line1\ndata: line2\n\n");
        parser.finish();
        let events = parser.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn sse_parser_finish_flushes_trailing_event_without_blank_line() {
        let mut parser = SseParser::new();
        parser.feed(b"data: {\"type\":\"message_stop\"}\n");
        assert!(parser.take_events().is_empty());
        parser.finish();
        let events = parser.take_events();
        assert_eq!(events.len(), 1);
    }

    // -- persistence ----------------------------------------------------------

    fn seed_target_row(conn: &rusqlite::Connection) -> (i64, i64) {
        conn.execute(
            "INSERT INTO environments (slug, name, created_at, updated_at) VALUES ('test','Test',1,1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO providers (key, name, created_at, updated_at) VALUES ('devin','Devin',1,1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO targets (provider_id, environment_id, updated_at) VALUES (1, 1, 1)",
            [],
        )
        .unwrap();
        (1, 1)
    }

    fn synthetic_result(protocol: Protocol, status: ProbeStatus, reason: &str) -> ProbeResult {
        ProbeResult {
            protocol,
            model: "m".to_string(),
            status,
            reason_code: reason.to_string(),
            detail: "detail".to_string(),
            http_status: Some(200),
            stream_completed: status == ProbeStatus::Pass,
            ttfb_ms: Some(12),
            duration_ms: Some(34),
            request_id: "req".to_string(),
            error_code: String::new(),
            started_at: 100,
        }
    }

    #[test]
    fn schema_insert_and_latest_roundtrip() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            let (env_id, target_id) = seed_target_row(conn);
            ensure_schema(conn)?;
            // Idempotent: applying the DDL twice is fine.
            ensure_schema(conn)?;

            let first = ProbeReport {
                results: vec![
                    synthetic_result(Protocol::Messages, ProbeStatus::Fail, "http_500"),
                    synthetic_result(Protocol::Chat, ProbeStatus::Pass, "ok"),
                ],
                started_at: 100,
                finished_at: 200,
            };
            assert_eq!(insert_report(conn, env_id, target_id, &first)?, 2);

            let mut newer = synthetic_result(Protocol::Messages, ProbeStatus::Pass, "ok");
            newer.started_at = 300;
            let second = ProbeReport {
                results: vec![newer],
                started_at: 300,
                finished_at: 400,
            };
            insert_report(conn, env_id, target_id, &second)?;

            let latest = latest_results(conn, target_id)?;
            assert_eq!(latest.len(), 2);
            let messages = latest
                .iter()
                .find(|r| r.protocol == Protocol::Messages)
                .unwrap();
            // The newer messages probe replaced the older failure.
            assert_eq!(messages.status, ProbeStatus::Pass);
            assert_eq!(messages.started_at, 300);
            assert_eq!(messages.reason_code, "ok");
            assert!(messages.stream_completed);
            assert_eq!(messages.ttfb_ms, Some(12));
            assert_eq!(messages.request_id, "req");
            let chat = latest
                .iter()
                .find(|r| r.protocol == Protocol::Chat)
                .unwrap();
            assert_eq!(chat.status, ProbeStatus::Pass);
            assert_eq!(chat.started_at, 100);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn latest_results_empty_for_unknown_target() {
        let db = Db::open_memory().unwrap();
        db.with(|conn| {
            seed_target_row(conn);
            ensure_schema(conn)?;
            assert!(latest_results(conn, 1)?.is_empty());
            Ok(())
        })
        .unwrap();
    }
}
