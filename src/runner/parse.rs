//! Parsers for headless Agent CLI stdout.
//!
//! The module is deliberately independent from `crate::models` so it can be
//! tested as a small standalone crate. `parse_output` accepts the same format
//! strings as `models::OutputFormat::as_str()`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

pub const FORMAT_CLAUDE_STREAM_JSON: &str = "claude_stream_json";
pub const FORMAT_CODEX_JSONL: &str = "codex_jsonl";
pub const FORMAT_GENERIC_JSON: &str = "generic_json";
pub const FORMAT_PLAIN_TEXT: &str = "plain_text";

/// Token counters reported by an agent, when the format exposes them.
///
/// The fields are intentionally optional: Claude and Codex use different
/// spellings and some generic JSON streams expose only a total. Cache and
/// reasoning sub-counters are not folded into these values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

impl TokenUsage {
    pub fn is_empty(self) -> bool {
        self.input_tokens.is_none() && self.output_tokens.is_none() && self.total_tokens.is_none()
    }
}

/// Only populated from the terminal event. Never inspect tool output, prompts
/// or assistant prose for these fields.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalError {
    pub message: String,
    pub request_id: Option<String>,
    pub code: Option<String>,
    pub param: Option<String>,
    pub retryable: Option<bool>,
    pub http_status: Option<u16>,
}

impl TerminalError {
    fn extract(event: &Value, fallback: &str) -> Self {
        fn token(value: &Value) -> Option<String> {
            let s = value.as_str()?;
            (!s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-[]".contains(&b)))
            .then(|| s.to_owned())
        }
        let mut result = Self::default();
        let mut node = event;
        let mut nested = Vec::new();
        for _ in 0..6 {
            result.request_id = result
                .request_id
                .or_else(|| token(&node["request_id"]))
                .or_else(|| token(&node["requestId"]));
            result.code = result.code.or_else(|| token(&node["code"]));
            result.param = result.param.or_else(|| token(&node["param"]));
            result.retryable = result
                .retryable
                .or_else(|| node.pointer("/details/retryable").and_then(Value::as_bool));
            result.http_status = result.http_status.or_else(|| {
                [
                    "api_error_status",
                    "status_code",
                    "statusCode",
                    "http_status",
                    "status",
                ]
                .iter()
                .find_map(|key| {
                    let n = node[*key]
                        .as_u64()
                        .or_else(|| node[*key].as_str()?.parse().ok())?;
                    (400..=599).contains(&n).then_some(n as u16)
                })
            });
            let Some(value) = node
                .get("error")
                .filter(|v| v.is_object() || v.is_string())
                .or_else(|| node.get("message"))
                .or_else(|| node.get("result"))
            else {
                break;
            };
            if value.is_object() {
                node = value;
                continue;
            }
            let Some(text) = value.as_str().map(str::trim) else {
                break;
            };
            // Codex also emits a plain HTTP wrapper around the response
            // body. Only trust a leading status in a terminal event.
            if let Some(rest) = text.strip_prefix("unexpected status ") {
                if let Some(status) = rest
                    .split([' ', ':'])
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .filter(|s| (400..=599).contains(s))
                {
                    result.http_status.get_or_insert(status);
                }
            }
            // Codex 0.169 omits the original JSON on an exhausted HTTP
            // retry. Take the Router ID only from this exact terminal form.
            if let Some(rest) = text.strip_prefix("exceeded retry limit, last status: ") {
                if let Some(status) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u16>().ok())
                    .filter(|n| (400..=599).contains(n))
                {
                    result.http_status.get_or_insert(status);
                    if let Some((_, id)) = rest.split_once(", request id: ") {
                        result.request_id = result.request_id.or_else(|| token(&Value::from(id)));
                    }
                }
            }
            if text.len() <= 65536 && text.starts_with('{') {
                if let Ok(inner @ Value::Object(_)) = serde_json::from_str(text) {
                    nested.push(inner);
                    node = nested.last().unwrap();
                    continue;
                }
            }
            result.message = clean_error_message(text).unwrap_or_default();
            break;
        }
        if result.message.is_empty() {
            result.message =
                error_message_from_value(event, 6).unwrap_or_else(|| fallback.to_owned());
        }
        result
    }
}

/// Normalized view of one agent invocation's stdout.
///
/// `assistant_text` is the concatenation of `assistant_messages`, separated by
/// one newline so independent messages cannot accidentally merge into one
/// token. Streaming-delta fallback in the generic parser is concatenated
/// without separators first, because a token may be split across deltas.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParsedOutput {
    /// Concatenated assistant text, suitable for answer matching.
    pub assistant_text: String,
    /// One entry per complete assistant message or text part that the parser
    /// could identify. Entries are not whitespace-normalized.
    pub assistant_messages: Vec<String>,
    /// Number of tool invocations, deduplicated across start/completion
    /// lifecycle events where the format exposes a stable call/item id.
    pub tool_calls: u64,
    /// Number of tool results or completed tool invocations observed.
    pub tool_results: u64,
    /// Errors reported by the agent stream itself. Multiple entries are kept
    /// because some formats can emit transient errors before a successful end.
    pub errors: Vec<String>,
    /// Advisory items can precede either a successful turn or an API failure.
    pub warnings: Vec<String>,
    pub terminal_error: Option<TerminalError>,
    /// Final or latest token usage observed in the stream.
    pub usage: Option<TokenUsage>,
    /// Whether a result/terminal event was observed. Plain text has no such
    /// event, so this is always false for that format.
    pub has_terminal_event: bool,
    /// Number of non-empty lines that were not valid JSON event objects.
    pub malformed_lines: usize,
    /// Structural parse failure. Individual bad lines are tolerated and only
    /// counted in `malformed_lines`; this is set when no JSON event could be
    /// parsed at all, or when the requested format name is unknown.
    pub parse_error: Option<String>,
    /// Model reported by the stream, when available (notably Claude init).
    pub model: Option<String>,
    /// Tool names reported by the stream, when available (notably Claude init).
    pub available_tools: Vec<String>,
    /// Agent-reported model rounds/turns, when available.
    pub num_turns: Option<u64>,
}

impl ParsedOutput {
    /// Whitespace-normalized assistant answer used by scenario matching.
    pub fn final_answer(&self) -> String {
        if self.terminal_error.is_some() {
            return String::new();
        }
        extract_final_answer(&self.assistant_text)
    }

    pub fn first_error(&self) -> Option<&str> {
        self.terminal_error
            .as_ref()
            .map(|e| e.message.as_str())
            .or_else(|| self.errors.last().map(String::as_str))
    }

    pub fn has_error(&self) -> bool {
        !self.errors.is_empty()
    }
}

/// Parse stdout using one of the `FORMAT_*` wire strings.
///
/// Unknown format names are a configuration error, not an agent failure, so
/// they produce an empty result with `parse_error` set rather than being
/// silently interpreted as another format.
pub fn parse_output(format: &str, stdout: &str) -> ParsedOutput {
    match format.trim() {
        FORMAT_CLAUDE_STREAM_JSON => parse_claude_stream_json(stdout),
        FORMAT_CODEX_JSONL => parse_codex_jsonl(stdout),
        FORMAT_GENERIC_JSON => parse_generic_json(stdout),
        FORMAT_PLAIN_TEXT => parse_plain_text(stdout),
        other => ParsedOutput {
            parse_error: Some(format!("unknown output format: {other}")),
            ..ParsedOutput::default()
        },
    }
}

/// Plain text fallback: stdout is the answer verbatim.
pub fn parse_plain_text(stdout: &str) -> ParsedOutput {
    let mut out = ParsedOutput::default();
    if !stdout.trim().is_empty() {
        out.assistant_messages.push(stdout.to_string());
    }
    rebuild_assistant_text(&mut out);
    out
}

/// Parse Claude Code / CodeBuddy `--output-format stream-json` output.
///
/// This reads complete `assistant` messages and deliberately ignores
/// `stream_event` partial-message deltas; otherwise the same answer would be
/// counted twice when `--include-partial-messages` is enabled.
pub fn parse_claude_stream_json(stdout: &str) -> ParsedOutput {
    let parsed = parse_json_events(stdout);
    let mut out = json_base_output(&parsed);
    let mut result_text: Option<String> = None;

    for event in &parsed.events {
        let Some(obj) = event.as_object() else {
            continue;
        };
        let event_type = get_str(obj, "type").unwrap_or("");
        match event_type {
            "system" => {
                if get_str(obj, "subtype") == Some("init") {
                    if let Some(model) = get_str(obj, "model") {
                        out.model = non_empty_string(model);
                    }
                    if let Some(tools) = obj.get("tools").and_then(Value::as_array) {
                        for tool in tools {
                            match tool {
                                Value::String(name) => {
                                    push_unique_string(&mut out.available_tools, name)
                                }
                                Value::Object(tool_obj) => {
                                    if let Some(name) = get_str(tool_obj, "name") {
                                        push_unique_string(&mut out.available_tools, name);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "assistant" => {
                if obj.get("error").is_some_and(meaningful_error_value)
                    || obj.get("is_error") == Some(&Value::Bool(true))
                {
                    continue;
                }
                if let Some(message) = obj.get("message") {
                    if let Some(usage) = find_usage(message, 5) {
                        // Per-message usage is only a fallback; a final result
                        // usage object overwrites it below.
                        out.usage = Some(usage);
                    }
                    let mut pieces = Vec::new();
                    if let Some(content) = message.get("content") {
                        collect_claude_assistant_content(content, &mut pieces, &mut out.tool_calls);
                    }
                    if !pieces.is_empty() {
                        push_message(&mut out.assistant_messages, &pieces.join("\n"));
                    }
                }
            }
            "user" => {
                if let Some(content) = obj.get("message").and_then(|m| m.get("content")) {
                    out.tool_results = out
                        .tool_results
                        .saturating_add(count_claude_tool_results(content));
                }
            }
            "result" => {
                out.has_terminal_event = true;
                if let Some(num_turns) = numeric_field(obj, &["num_turns", "numTurns"]) {
                    out.num_turns = Some(num_turns);
                }
                if let Some(usage) = obj.get("usage").and_then(usage_from_object_value) {
                    out.usage = Some(usage);
                } else if let Some(usage) = find_usage(event, 4) {
                    out.usage = Some(usage);
                }
                let subtype = get_str(obj, "subtype").unwrap_or("");
                let is_error = obj
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| subtype.contains("error"));
                if is_error
                    || numeric_field(obj, &["api_error_status"])
                        .is_some_and(|s| (400..600).contains(&s))
                {
                    let failure = TerminalError::extract(
                        event,
                        if subtype.starts_with("error") {
                            subtype
                        } else {
                            "agent reported an error"
                        },
                    );
                    push_error(&mut out.errors, &failure.message);
                    out.terminal_error = Some(failure);
                    result_text = None;
                } else if let Some(result) = get_str(obj, "result") {
                    result_text = non_empty_string(result);
                }
            }
            "error" => {
                if let Some(message) = error_message_from_value(event, 6) {
                    push_error(&mut out.errors, message);
                }
            }
            _ => {}
        }
    }

    // `result.result` is the final answer in Claude stream-json. Normally the
    // same text is already present in assistant events; use it as a fallback
    // for truncated or older streams that only kept the terminal event.
    if out.assistant_messages.is_empty() {
        if let Some(result) = result_text {
            push_message(&mut out.assistant_messages, &result);
        }
    }
    rebuild_assistant_text(&mut out);
    out
}

/// Parse `codex exec --json` JSONL output.
pub fn parse_codex_jsonl(stdout: &str) -> ParsedOutput {
    let parsed = parse_json_events(stdout);
    let mut out = json_base_output(&parsed);
    let mut seen_tool_calls = HashSet::new();
    let mut seen_tool_results = HashSet::new();

    for event in &parsed.events {
        let Some(obj) = event.as_object() else {
            continue;
        };
        let event_type = get_str(obj, "type").unwrap_or("");
        match event_type {
            "item.started" | "item.updated" | "item.completed" => {
                let Some(item) = obj.get("item").and_then(Value::as_object) else {
                    continue;
                };
                let item_type = normalized_kind(
                    get_str(item, "type")
                        .or_else(|| get_str(item, "item_type"))
                        .or_else(|| get_str(item, "itemType"))
                        .or_else(|| get_str(obj, "item_type"))
                        .or_else(|| get_str(obj, "itemType"))
                        .unwrap_or(""),
                );
                let completed = event_type == "item.completed";

                if completed && is_codex_agent_message_type(&item_type) {
                    if let Some(text) = extract_codex_item_text(item) {
                        push_message(&mut out.assistant_messages, &text);
                    }
                }

                if is_codex_tool_item_type(&item_type) {
                    let key = stable_item_key(item, &item_type);
                    if let Some(key) = key {
                        if seen_tool_calls.insert(key.clone()) {
                            out.tool_calls = out.tool_calls.saturating_add(1);
                        }
                        if completed && seen_tool_results.insert(key) {
                            out.tool_results = out.tool_results.saturating_add(1);
                        }
                    } else if completed {
                        // Without an id there is no safe way to pair started
                        // and completed events, so count only the completion.
                        out.tool_calls = out.tool_calls.saturating_add(1);
                        out.tool_results = out.tool_results.saturating_add(1);
                    }
                }

                if item_type == "error" {
                    if let Some(message) = error_message_from_map(item, 5) {
                        push_error(&mut out.warnings, message);
                    }
                }
            }
            "turn.completed" => {
                out.has_terminal_event = true;
                if let Some(usage) = obj.get("usage").and_then(usage_from_object_value) {
                    out.usage = Some(usage);
                }
            }
            "turn.failed" => {
                out.has_terminal_event = true;
                let failure = TerminalError::extract(event, "codex turn failed");
                push_error(&mut out.errors, &failure.message);
                out.terminal_error = Some(failure);
            }
            "error" => {
                // Codex can emit transient reconnect notices as type=error;
                // record the diagnostic but do not treat it as terminal.
                if let Some(message) = error_message_from_value(event, 6) {
                    push_error(&mut out.errors, message);
                }
            }
            _ => {}
        }
    }

    rebuild_assistant_text(&mut out);
    out
}

/// Best-effort parser for generic JSON event streams.
///
/// It handles the common OpenCode/Pi/Grok shapes directly and then falls back
/// to recursive extraction of assistant-owned `text`/`content`/`message`
/// fields. User, system, reasoning and tool payloads are skipped. When both
/// complete messages and streaming deltas exist, complete messages win so the
/// answer is not duplicated.
pub fn parse_generic_json(stdout: &str) -> ParsedOutput {
    let parsed = parse_json_events(stdout);
    let mut out = json_base_output(&parsed);
    let mut authoritative = Vec::new();
    let mut stream = StreamAssembler::default();
    let mut tool_tracker = GenericToolTracker::default();

    for event in &parsed.events {
        let Some(obj) = event.as_object() else {
            continue;
        };
        let event_type = normalized_kind(get_str(obj, "type").unwrap_or(""));

        scan_generic_tool_calls(event, &event_type, &mut tool_tracker, 0);
        collect_generic_errors(event, &mut out.errors, 0);

        if let Some(usage) = find_usage(event, 6) {
            out.usage = Some(usage);
        }
        if out.num_turns.is_none() {
            out.num_turns = numeric_field(obj, &["num_turns", "numTurns"]);
        }
        if out.model.is_none() {
            out.model = extract_model(event, 4);
        }
        if generic_event_is_terminal(obj, &event_type) {
            out.has_terminal_event = true;
        }

        extract_generic_event_text(event, &event_type, &mut authoritative, &mut stream);
    }

    out.tool_calls = tool_tracker.call_count();
    out.tool_results = tool_tracker.result_count();

    if !authoritative.is_empty() {
        out.assistant_messages = authoritative;
    } else {
        let streamed = stream.concat();
        if !streamed.trim().is_empty() {
            out.assistant_messages.push(streamed);
        }
    }
    rebuild_assistant_text(&mut out);
    out
}

/// Extract the final answer for scenario matching.
///
/// The returned string is trimmed and all whitespace runs are collapsed to a
/// single ASCII space. This is intentionally a matching representation, not a
/// display representation: it removes accidental leading/trailing blank lines
/// and makes simple `contains` checks robust.
pub fn extract_final_answer(text: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Normalize a numeric answer by removing commas and all whitespace, as
/// required by the `basic` scenario.
pub fn normalize_digit_answer(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && *ch != ',' && *ch != '，')
        .collect()
}

/// Whether `answer` contains the expected digit string after commas and
/// whitespace are removed from both strings.
pub fn answer_contains_digits(answer: &str, expected_digits: &str) -> bool {
    let expected = normalize_digit_answer(expected_digits);
    if expected.is_empty() {
        return false;
    }
    normalize_digit_answer(answer).contains(&expected)
}

/// Whether the whitespace-normalized answer contains a non-empty secret or
/// code word. Matching is case-sensitive because scenario tokens are exact.
pub fn answer_contains_token(answer: &str, expected: &str) -> bool {
    let expected = extract_final_answer(expected);
    !expected.is_empty() && extract_final_answer(answer).contains(&expected)
}

struct JsonEvents {
    events: Vec<Value>,
    malformed_lines: usize,
    non_empty_lines: usize,
}

fn parse_json_events(stdout: &str) -> JsonEvents {
    let mut events = Vec::new();
    let mut malformed_lines = 0usize;
    let mut non_empty_lines = 0usize;

    for raw_line in stdout.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        non_empty_lines = non_empty_lines.saturating_add(1);
        match serde_json::from_str::<Value>(line) {
            Ok(value) if value.is_object() => events.push(value),
            _ => malformed_lines = malformed_lines.saturating_add(1),
        }
    }

    // Be liberal for generic clients that print one pretty JSON document or a
    // JSON array instead of strict JSONL. This fallback only runs when strict
    // line parsing found no event objects.
    if events.is_empty() && non_empty_lines > 0 {
        if let Ok(document) = serde_json::from_str::<Value>(stdout) {
            let mut recovered = Vec::new();
            match document {
                Value::Object(_) => recovered.push(document),
                Value::Array(items) => recovered.extend(items.into_iter().filter(Value::is_object)),
                _ => {}
            }
            if !recovered.is_empty() {
                events = recovered;
                malformed_lines = 0;
            }
        }
    }

    JsonEvents {
        events,
        malformed_lines,
        non_empty_lines,
    }
}

fn json_base_output(parsed: &JsonEvents) -> ParsedOutput {
    let mut out = ParsedOutput {
        malformed_lines: parsed.malformed_lines,
        ..ParsedOutput::default()
    };
    if parsed.events.is_empty() && parsed.non_empty_lines > 0 {
        out.parse_error = Some("no valid JSON event objects".to_string());
    }
    out
}

fn rebuild_assistant_text(out: &mut ParsedOutput) {
    out.assistant_text = join_messages(&out.assistant_messages);
}

fn join_messages(messages: &[String]) -> String {
    messages
        .iter()
        .filter(|message| !message.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn get_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn non_empty_string(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn push_message(messages: &mut Vec<String>, text: &str) {
    if !text.trim().is_empty() {
        messages.push(text.to_string());
    }
}

fn push_unique_string(items: &mut Vec<String>, text: &str) {
    if let Some(text) = non_empty_string(text) {
        if !items.iter().any(|item| item == &text) {
            items.push(text);
        }
    }
}

fn push_authoritative_fragment(messages: &mut Vec<String>, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut() {
        if last == text {
            return;
        }
        // Some JSON streams republish cumulative snapshots of the same text
        // part. Coalesce only adjacent snapshots; real repeated answers in
        // separate turns are normally separated by another event/message.
        if text.len() > last.len() && text.starts_with(last.as_str()) && last.len() >= 4 {
            *last = text.to_string();
            return;
        }
        if last.len() > text.len() && last.starts_with(text) && text.len() >= 4 {
            return;
        }
    }
    messages.push(text.to_string());
}

fn push_error(errors: &mut Vec<String>, message: impl AsRef<str>) {
    if let Some(message) = clean_error_message(message.as_ref()) {
        if !errors.iter().any(|existing| existing == &message) {
            errors.push(message);
        }
    }
}

fn clean_error_message(message: &str) -> Option<String> {
    let collapsed = extract_final_answer(message);
    if collapsed.is_empty() {
        return None;
    }
    const MAX_ERROR_CHARS: usize = 400;
    if collapsed.chars().count() <= MAX_ERROR_CHARS {
        Some(collapsed)
    } else {
        let mut short = collapsed
            .chars()
            .take(MAX_ERROR_CHARS.saturating_sub(1))
            .collect::<String>();
        short.push('…');
        Some(short)
    }
}

fn normalized_kind(kind: &str) -> String {
    kind.trim()
        .chars()
        .map(|ch| {
            if ch == '.' || ch == '-' || ch == ' ' {
                '_'
            } else {
                ch.to_ascii_lowercase()
            }
        })
        .collect()
}

fn numeric_value(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().and_then(|n| u64::try_from(n).ok())),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn numeric_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| obj.get(*key).and_then(numeric_value))
}

fn usage_from_object_value(value: &Value) -> Option<TokenUsage> {
    let obj = value.as_object()?;
    usage_from_map(obj)
}

fn usage_from_map(obj: &Map<String, Value>) -> Option<TokenUsage> {
    let usage = TokenUsage {
        input_tokens: numeric_field(
            obj,
            &[
                "input_tokens",
                "inputTokens",
                "input",
                "prompt_tokens",
                "promptTokens",
            ],
        ),
        output_tokens: numeric_field(
            obj,
            &[
                "output_tokens",
                "outputTokens",
                "output",
                "completion_tokens",
                "completionTokens",
            ],
        ),
        total_tokens: numeric_field(
            obj,
            &["total_tokens", "totalTokens", "total", "totalTokenCount"],
        ),
    };
    if usage.is_empty() {
        None
    } else {
        Some(usage)
    }
}

fn find_usage(value: &Value, depth: usize) -> Option<TokenUsage> {
    if depth == 0 {
        return None;
    }
    match value {
        Value::Object(obj) => {
            for key in ["usage", "tokens", "token_usage", "tokenUsage"] {
                if let Some(child) = obj.get(key) {
                    if let Some(usage) = usage_from_object_value(child) {
                        return Some(usage);
                    }
                }
            }
            if let Some(usage) = usage_from_map(obj) {
                return Some(usage);
            }
            obj.values()
                .filter(|child| child.is_object() || child.is_array())
                .find_map(|child| find_usage(child, depth - 1))
        }
        Value::Array(items) => items
            .iter()
            .filter(|child| child.is_object() || child.is_array())
            .find_map(|child| find_usage(child, depth - 1)),
        _ => None,
    }
}

fn error_message_from_value(value: &Value, depth: usize) -> Option<String> {
    if depth == 0 {
        return None;
    }
    match value {
        Value::String(s) => clean_error_message(s),
        Value::Number(n) => clean_error_message(&n.to_string()),
        Value::Bool(true) => Some("error".to_string()),
        Value::Object(obj) => error_message_from_map(obj, depth),
        _ => None,
    }
}

fn error_message_from_map(obj: &Map<String, Value>, depth: usize) -> Option<String> {
    if depth == 0 {
        return None;
    }
    for key in [
        "message",
        "error_message",
        "errorMessage",
        "finalError",
        "detail",
        "errorDescription",
    ] {
        if let Some(message) = obj.get(key).and_then(Value::as_str) {
            if let Some(message) = clean_error_message(message) {
                return Some(message);
            }
        }
    }
    if let Some(error) = obj.get("error") {
        if meaningful_error_value(error) {
            if let Some(message) = error_message_from_value(error, depth - 1) {
                return Some(message);
            }
        }
    }
    if let Some(data) = obj.get("data") {
        if let Some(message) = error_message_from_value(data, depth - 1) {
            return Some(message);
        }
    }
    for key in ["result", "reason", "title", "name", "code"] {
        if let Some(message) = obj.get(key).and_then(Value::as_str) {
            if let Some(message) = clean_error_message(message) {
                return Some(message);
            }
        }
    }
    None
}

fn meaningful_error_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(obj) => !obj.is_empty(),
        Value::Number(_) => true,
    }
}

fn collect_claude_assistant_content(
    content: &Value,
    pieces: &mut Vec<String>,
    tool_calls: &mut u64,
) {
    match content {
        Value::String(text) => {
            if !text.trim().is_empty() {
                pieces.push(text.to_string());
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                collect_claude_assistant_content(block, pieces, tool_calls);
            }
        }
        Value::Object(obj) => {
            let block_type = normalized_kind(get_str(obj, "type").unwrap_or(""));
            if is_tool_use_type(&block_type) {
                *tool_calls = tool_calls.saturating_add(1);
                return;
            }
            if matches!(
                block_type.as_str(),
                "text" | "output_text" | "assistant_text"
            ) {
                if let Some(text) = get_str(obj, "text") {
                    if !text.trim().is_empty() {
                        pieces.push(text.to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

fn count_claude_tool_results(content: &Value) -> u64 {
    match content {
        Value::Array(blocks) => blocks.iter().map(count_claude_tool_results).sum(),
        Value::Object(obj) => {
            let block_type = normalized_kind(get_str(obj, "type").unwrap_or(""));
            if is_tool_result_type(&block_type) {
                1
            } else if let Some(nested) = obj.get("content") {
                count_claude_tool_results(nested)
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn is_tool_use_type(kind: &str) -> bool {
    kind == "tool_use" || kind == "toolcall" || kind == "tool_call" || kind.ends_with("_tool_use")
}

fn is_tool_result_type(kind: &str) -> bool {
    kind == "tool_result" || kind == "tool_end" || kind.ends_with("_tool_result")
}

fn is_codex_agent_message_type(kind: &str) -> bool {
    matches!(kind, "agent_message" | "assistant_message")
}

fn extract_codex_item_text(item: &Map<String, Value>) -> Option<String> {
    if let Some(text) = get_str(item, "text") {
        return non_empty_string(text);
    }
    if let Some(content) = item.get("content") {
        match content {
            Value::String(text) => return non_empty_string(text),
            Value::Array(blocks) => {
                let mut pieces = Vec::new();
                for block in blocks {
                    if let Some(block_obj) = block.as_object() {
                        if normalized_kind(get_str(block_obj, "type").unwrap_or("")) == "text" {
                            if let Some(text) = get_str(block_obj, "text") {
                                if !text.trim().is_empty() {
                                    pieces.push(text.to_string());
                                }
                            }
                        }
                    } else if let Some(text) = block.as_str() {
                        if !text.trim().is_empty() {
                            pieces.push(text.to_string());
                        }
                    }
                }
                if !pieces.is_empty() {
                    return Some(pieces.join("\n"));
                }
            }
            _ => {}
        }
    }
    get_str(item, "message").and_then(non_empty_string)
}

fn is_codex_tool_item_type(kind: &str) -> bool {
    matches!(
        kind,
        "command_execution" | "mcp_tool_call" | "web_search" | "file_change" | "collab_tool_call"
    )
}

fn stable_item_key(item: &Map<String, Value>, item_type: &str) -> Option<String> {
    for key in ["id", "item_id", "itemId", "tool_call_id", "toolCallId"] {
        if let Some(id) = get_str(item, key) {
            if !id.trim().is_empty() {
                return Some(format!("{item_type}:{id}"));
            }
        }
    }
    None
}

/// Ordered reconstruction buffer for generic streaming text deltas.
///
/// Pi indexes content blocks. Grok-style streams normally have no index; those
/// chunks share block zero and therefore concatenate exactly in input order.
/// A `text_end`/`content` event replaces earlier deltas for the same block.
#[derive(Default)]
struct StreamAssembler {
    blocks: BTreeMap<u64, String>,
}

impl StreamAssembler {
    fn push_delta(&mut self, content_index: Option<u64>, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.blocks
            .entry(content_index.unwrap_or(0))
            .or_default()
            .push_str(delta);
    }

    fn finish_block(&mut self, content_index: Option<u64>, content: &str) {
        self.blocks
            .insert(content_index.unwrap_or(0), content.to_string());
    }

    fn concat(&self) -> String {
        self.blocks.values().cloned().collect()
    }
}

#[derive(Default)]
struct GenericToolTracker {
    call_ids: HashSet<String>,
    result_ids: HashSet<String>,
    anonymous_calls: u64,
    anonymous_results: u64,
}

impl GenericToolTracker {
    fn record_call(&mut self, obj: &Map<String, Value>, allow_anonymous: bool) {
        if let Some(id) = generic_tool_id(obj) {
            // Tool ids are stable across lifecycle events even when the event
            // type changes (`tool_execution_start` -> `tool_execution_end`).
            self.call_ids.insert(id.to_string());
            return;
        }
        if allow_anonymous {
            self.anonymous_calls = self.anonymous_calls.saturating_add(1);
        }
    }

    fn record_result(&mut self, obj: &Map<String, Value>) {
        if let Some(id) = generic_tool_id(obj) {
            self.result_ids.insert(id.to_string());
        } else {
            self.anonymous_results = self.anonymous_results.saturating_add(1);
        }
    }

    fn call_count(&self) -> u64 {
        self.anonymous_calls
            .saturating_add(self.call_ids.len() as u64)
    }

    fn result_count(&self) -> u64 {
        self.anonymous_results
            .saturating_add(self.result_ids.len() as u64)
    }
}

fn generic_tool_id(obj: &Map<String, Value>) -> Option<&str> {
    for key in [
        "toolCallId",
        "tool_call_id",
        "toolUseId",
        "tool_use_id",
        "callID",
        "callId",
        "id",
    ] {
        if let Some(id) = get_str(obj, key) {
            if !id.trim().is_empty() {
                return Some(id);
            }
        }
    }
    None
}

fn scan_generic_tool_calls(
    value: &Value,
    inherited_kind: &str,
    tracker: &mut GenericToolTracker,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Object(obj) => {
            let own_kind = normalized_kind(
                get_str(obj, "type")
                    .or_else(|| get_str(obj, "kind"))
                    .unwrap_or(inherited_kind),
            );
            let role_kind = object_role(obj).map(normalized_kind);
            let role_is_tool_result = matches!(
                role_kind.as_deref(),
                Some("toolresult" | "tool_result" | "tool")
            );
            let is_result = role_is_tool_result
                || is_tool_result_type(&own_kind)
                || generic_tool_completion(&own_kind, obj);
            // OpenCode-style events put the invocation details in a nested
            // typed object (`part.type == "tool"`). Counting both the wrapper
            // and that object would double-count one call.
            let has_typed_tool_child = obj.values().any(|child| {
                child
                    .as_object()
                    .map(|child_obj| {
                        let child_kind = normalized_kind(
                            get_str(child_obj, "type")
                                .or_else(|| get_str(child_obj, "kind"))
                                .unwrap_or(""),
                        );
                        is_generic_tool_call_type(&child_kind)
                    })
                    .unwrap_or(false)
            });
            if is_tool_result_type(&own_kind) || role_is_tool_result {
                if !has_typed_tool_child {
                    tracker.record_result(obj);
                }
            } else if is_generic_tool_call_type(&own_kind) {
                let lifecycle_is_end = own_kind.contains("_end")
                    || own_kind.contains("_update")
                    || own_kind.contains("completed");
                if !has_typed_tool_child {
                    tracker.record_call(obj, !lifecycle_is_end);
                }
            }
            if is_result && is_generic_tool_call_type(&own_kind) && !has_typed_tool_child {
                tracker.record_result(obj);
            }
            for child in obj.values() {
                if child.is_object() || child.is_array() {
                    scan_generic_tool_calls(child, "", tracker, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                scan_generic_tool_calls(child, "", tracker, depth + 1);
            }
        }
        _ => {}
    }
}

fn is_generic_tool_call_type(kind: &str) -> bool {
    kind == "tool"
        || kind == "tool_start"
        || is_tool_use_type(kind)
        || kind.starts_with("tool_execution")
        || kind.starts_with("tool_invocation")
        || kind.contains("tool_call")
        || kind == "function_call"
        || matches!(
            kind,
            "command_execution"
                | "mcp_tool_call"
                | "web_search"
                | "file_change"
                | "collab_tool_call"
        )
}

fn generic_tool_completion(kind: &str, obj: &Map<String, Value>) -> bool {
    if kind.ends_with("_end") || kind.ends_with("_completed") {
        return true;
    }
    let direct_status = get_str(obj, "status").map(normalized_kind);
    let state = obj.get("state").and_then(Value::as_object);
    let state_status = state
        .and_then(|state| get_str(state, "status"))
        .map(normalized_kind);
    let finished_status = |status: Option<String>| {
        matches!(
            status.as_deref(),
            Some("completed" | "failed" | "success" | "error")
        )
    };
    finished_status(direct_status)
        || finished_status(state_status)
        || obj.contains_key("result")
        || obj.contains_key("rawOutput")
        || obj.contains_key("output")
        || state
            .map(|state| state.contains_key("output") || state.contains_key("result"))
            .unwrap_or(false)
}

fn collect_generic_errors(value: &Value, errors: &mut Vec<String>, depth: usize) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Object(obj) => {
            let kind = normalized_kind(get_str(obj, "type").unwrap_or(""));
            let explicit_error = kind == "error"
                || obj
                    .get("is_error")
                    .or_else(|| obj.get("isError"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            if explicit_error {
                if let Some(message) = error_message_from_value(value, 7) {
                    push_error(errors, message);
                }
            }
            for key in [
                "error",
                "errorMessage",
                "error_message",
                "finalError",
                "final_error",
            ] {
                if let Some(error) = obj.get(key) {
                    if meaningful_error_value(error) {
                        if let Some(message) = error_message_from_value(error, 7) {
                            push_error(errors, message);
                        }
                    }
                }
            }
            for child in obj.values() {
                if child.is_object() || child.is_array() {
                    collect_generic_errors(child, errors, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_generic_errors(child, errors, depth + 1);
            }
        }
        _ => {}
    }
}

fn extract_model(value: &Value, depth: usize) -> Option<String> {
    if depth == 0 {
        return None;
    }
    match value {
        Value::Object(obj) => {
            if let Some(model) = get_str(obj, "model").and_then(non_empty_string) {
                return Some(model);
            }
            if let Some(model_obj) = obj.get("model").and_then(Value::as_object) {
                for key in ["id", "modelID", "modelId", "name"] {
                    if let Some(model) = get_str(model_obj, key).and_then(non_empty_string) {
                        return Some(model);
                    }
                }
            }
            obj.values()
                .filter(|child| child.is_object() || child.is_array())
                .find_map(|child| extract_model(child, depth - 1))
        }
        Value::Array(items) => items
            .iter()
            .filter(|child| child.is_object() || child.is_array())
            .find_map(|child| extract_model(child, depth - 1)),
        _ => None,
    }
}

fn generic_event_is_terminal(obj: &Map<String, Value>, kind: &str) -> bool {
    match kind {
        "result" | "done" | "end" | "final" | "agent_end" | "agent_settled" | "run_complete"
        | "run_completed" | "run_finished" | "turn_complete" | "turn_completed" | "turn_end"
        | "turn_finished" => return true,
        "error" => return true,
        "step_finish" | "step_finished" => {
            let reason = get_str(obj, "reason")
                .or_else(|| get_str(obj, "finishReason"))
                .or_else(|| get_str(obj, "finish_reason"))
                .or_else(|| {
                    obj.get("part")
                        .and_then(Value::as_object)
                        .and_then(|part| get_str(part, "reason"))
                });
            if let Some(reason) = reason.map(normalized_kind) {
                return matches!(
                    reason.as_str(),
                    "stop"
                        | "end"
                        | "end_turn"
                        | "done"
                        | "complete"
                        | "completed"
                        | "final"
                        | "length"
                        | "max_tokens"
                        | "error"
                );
            }
            return false;
        }
        _ => {}
    }
    if kind.is_empty() && (obj.contains_key("stopReason") || obj.contains_key("stop_reason")) {
        return true;
    }
    false
}

fn extract_generic_event_text(
    event: &Value,
    event_type: &str,
    authoritative: &mut Vec<String>,
    stream: &mut StreamAssembler,
) {
    let Some(obj) = event.as_object() else {
        return;
    };

    match event_type {
        "message_update" => {
            if let Some(update) = obj.get("assistantMessageEvent").and_then(Value::as_object) {
                collect_stream_update(update, stream);
            }
        }
        "text_delta" | "content_block_delta" => {
            collect_stream_update(obj, stream);
        }
        "text_end" => {
            let content_index = obj.get("contentIndex").and_then(numeric_value);
            if let Some(content) = get_str(obj, "content").or_else(|| get_str(obj, "text")) {
                stream.finish_block(content_index, content);
            }
        }
        "text" | "output_text" => {
            if let Some(part) = obj.get("part").and_then(Value::as_object) {
                if let Some(text) = get_str(part, "text") {
                    push_authoritative_fragment(authoritative, text);
                    return;
                }
            }
            if let Some(data) = get_str(obj, "data") {
                stream.push_delta(None, data);
            } else if let Some(delta) = get_str(obj, "delta") {
                stream.push_delta(None, delta);
            } else if let Some(text) = get_str(obj, "text") {
                stream.push_delta(None, text);
            }
        }
        "result" => {
            let status = normalized_kind(get_str(obj, "status").unwrap_or(""));
            if !matches!(status.as_str(), "error" | "interrupted" | "cancelled") {
                if let Some(summary) = get_str(obj, "summary") {
                    push_authoritative_fragment(authoritative, summary);
                } else if let Some(result) = get_str(obj, "result") {
                    push_authoritative_fragment(authoritative, result);
                }
            }
        }
        _ => {
            collect_assistant_text_recursive(event, authoritative, 0);
        }
    }
}

fn collect_stream_update(update: &Map<String, Value>, stream: &mut StreamAssembler) {
    let update_type = normalized_kind(get_str(update, "type").unwrap_or(""));
    let content_index = update.get("contentIndex").and_then(numeric_value);
    if update_type.contains("text_delta") || update_type == "delta" {
        if let Some(delta) = get_str(update, "delta") {
            stream.push_delta(content_index, delta);
        } else if let Some(delta_obj) = update.get("delta").and_then(Value::as_object) {
            if let Some(text) = get_str(delta_obj, "text") {
                stream.push_delta(content_index, text);
            }
        }
        return;
    }
    if update_type == "text_end" {
        if let Some(content) = get_str(update, "content").or_else(|| get_str(update, "text")) {
            stream.finish_block(content_index, content);
        }
    }
}

fn collect_assistant_text_recursive(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 10 {
        return;
    }
    match value {
        Value::Object(obj) => {
            if object_is_user_system_or_tool(obj) {
                return;
            }
            if object_is_assistantish(obj)
                || object_is_textish(obj)
                || object_has_direct_text_payload(obj)
            {
                collect_text_payload(obj, out, 0);
                return;
            }
            for (key, child) in obj {
                // Error payloads are diagnostics, never assistant text.
                if normalized_kind(key).contains("error") {
                    continue;
                }
                if child.is_object() || child.is_array() {
                    collect_assistant_text_recursive(child, out, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_assistant_text_recursive(child, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn object_has_direct_text_payload(obj: &Map<String, Value>) -> bool {
    [
        "text", "content", "data", "delta", "message", "result", "answer",
    ]
    .iter()
    .any(|key| {
        obj.get(*key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    })
}

fn object_role(obj: &Map<String, Value>) -> Option<&str> {
    get_str(obj, "role").or_else(|| {
        obj.get("info")
            .and_then(Value::as_object)
            .and_then(|info| get_str(info, "role"))
    })
}

fn object_is_user_system_or_tool(obj: &Map<String, Value>) -> bool {
    if let Some(role) = object_role(obj).map(normalized_kind) {
        // A role-tagged object is authoritative about its provenance. Unknown
        // non-assistant roles (toolResult, custom, bashExecution, future
        // extensions) are context/tool material, not final assistant text.
        if !role.is_empty() && !matches!(role.as_str(), "assistant" | "agent" | "model" | "ai") {
            return true;
        }
    }
    let kind = normalized_kind(
        get_str(obj, "type")
            .or_else(|| get_str(obj, "kind"))
            .unwrap_or(""),
    );
    if kind.starts_with("tool")
        || kind.contains("tool_call")
        || is_tool_use_type(&kind)
        || is_tool_result_type(&kind)
    {
        return true;
    }
    matches!(
        kind.as_str(),
        "user"
            | "system"
            | "tool"
            | "toolcall"
            | "function"
            | "function_call"
            | "reasoning"
            | "thinking"
            | "thought"
            | "error"
            | "command_execution"
            | "mcp_tool_call"
            | "file_change"
            | "web_search"
            | "collab_tool_call"
            | "todo"
            | "todo_list"
            | "plan_update"
    )
}

fn object_is_assistantish(obj: &Map<String, Value>) -> bool {
    if let Some(role) = object_role(obj).map(normalized_kind) {
        if matches!(role.as_str(), "assistant" | "agent" | "model" | "ai") {
            return true;
        }
    }
    matches!(
        normalized_kind(get_str(obj, "type").unwrap_or("")).as_str(),
        "assistant" | "assistant_message" | "agent_message"
    )
}

fn object_is_textish(obj: &Map<String, Value>) -> bool {
    matches!(
        normalized_kind(get_str(obj, "type").unwrap_or("")).as_str(),
        "text" | "output_text" | "assistant_text"
    )
}

fn collect_text_payload(obj: &Map<String, Value>, out: &mut Vec<String>, depth: usize) {
    if depth > 8 || object_is_user_system_or_tool(obj) {
        return;
    }
    for key in [
        "text", "content", "parts", "data", "delta", "message", "result", "answer",
    ] {
        if let Some(value) = obj.get(key) {
            collect_text_payload_value(value, out, depth + 1);
        }
    }
}

fn collect_text_payload_value(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 8 {
        return;
    }
    match value {
        Value::String(text) => push_authoritative_fragment(out, text),
        Value::Array(items) => {
            for item in items {
                collect_text_payload_value(item, out, depth + 1);
            }
        }
        Value::Object(obj) => {
            if !object_is_user_system_or_tool(obj) {
                collect_text_payload(obj, out, depth + 1);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_stream_json_normal_tool_flow() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init","model":"claude-sonnet-4-5","tools":["Read","Bash"]}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"I will read it."}],"usage":{"input_tokens":10,"output_tokens":4}}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"validator-secret.txt"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"TSV-0123456789abcdef"}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"TSV-0123456789abcdef"}]}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false,"num_turns":2,"result":"TSV-0123456789abcdef","usage":{"input_tokens":30,"output_tokens":9}}"#,
            "\n"
        );
        let parsed = parse_claude_stream_json(stdout);
        assert_eq!(parsed.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(parsed.available_tools, vec!["Read", "Bash"]);
        assert_eq!(parsed.assistant_messages.len(), 2);
        assert!(parsed.assistant_text.contains("TSV-0123456789abcdef"));
        assert_eq!(parsed.tool_calls, 1);
        assert_eq!(parsed.tool_results, 1);
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.num_turns, Some(2));
        assert_eq!(parsed.usage.unwrap().input_tokens, Some(30));
        assert_eq!(parsed.usage.unwrap().output_tokens, Some(9));
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.malformed_lines, 0);
        assert!(parsed.parse_error.is_none());
    }

    #[test]
    fn claude_stream_json_tolerates_bad_lines_and_error_result() {
        let stdout = concat!(
            "not json\n",
            "{\"type\":\"assistant\",\"message\":\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"partial answer"}]}}"#,
            "\n",
            r#"{"type":"result","subtype":"error","is_error":true,"result":"rate limit exceeded","usage":{"input_tokens":3,"output_tokens":1}}"#,
            "\n"
        );
        let parsed = parse_claude_stream_json(stdout);
        assert_eq!(parsed.malformed_lines, 2);
        assert!(parsed.parse_error.is_none());
        assert_eq!(parsed.assistant_text, "partial answer");
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.errors, vec!["rate limit exceeded"]);
    }

    #[test]
    fn claude_stream_json_empty_output_is_valid_empty_result() {
        let parsed = parse_claude_stream_json("");
        assert_eq!(parsed, ParsedOutput::default());
    }

    #[test]
    fn claude_stream_json_result_text_is_fallback_answer() {
        let stdout = concat!(
            r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"592245","usage":{"input_tokens":7,"output_tokens":3}}"#,
            "\n"
        );
        let parsed = parse_claude_stream_json(stdout);
        assert_eq!(parsed.assistant_text, "592245");
        assert_eq!(parsed.assistant_messages, vec!["592245"]);
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.usage.unwrap().output_tokens, Some(3));
    }

    #[test]
    fn codex_jsonl_normal_message_tool_and_usage() {
        let stdout = concat!(
            r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n",
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"cat validator-secret.txt","status":"in_progress"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cat validator-secret.txt","aggregated_output":"TSV-abcdef0123456789\n","exit_code":0,"status":"completed"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"TSV-abcdef0123456789"}}"#,
            "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122}}"#,
            "\n"
        );
        let parsed = parse_codex_jsonl(stdout);
        assert_eq!(parsed.assistant_text, "TSV-abcdef0123456789");
        assert_eq!(parsed.tool_calls, 1);
        assert_eq!(parsed.tool_results, 1);
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.usage.unwrap().input_tokens, Some(24763));
        assert_eq!(parsed.usage.unwrap().output_tokens, Some(122));
        assert!(parsed.errors.is_empty());
    }

    #[test]
    fn codex_jsonl_tolerates_bad_lines_legacy_item_and_turn_failure() {
        let stdout = concat!(
            "garbage\n",
            r#"{"type":"item.completed","item":{"id":"item_0","item_type":"assistant_message","text":"OBSIDIAN-47"}}"#,
            "\n",
            r#"{"type":"turn.failed","error":{"message":"model response stream ended unexpectedly"}}"#,
            "\n"
        );
        let parsed = parse_codex_jsonl(stdout);
        assert_eq!(parsed.malformed_lines, 1);
        assert!(parsed.parse_error.is_none());
        assert_eq!(parsed.assistant_text, "OBSIDIAN-47");
        assert!(parsed.has_terminal_event);
        assert_eq!(
            parsed.errors,
            vec!["model response stream ended unexpectedly"]
        );
    }

    #[test]
    fn codex_jsonl_retry_limit_keeps_terminal_http_status_and_request_id() {
        let output = parse_codex_jsonl(concat!(
            r#"{"type":"error","message":"Reconnecting... 1/5 (exceeded retry limit, last status: 429 Too Many Requests, request id: earlier)"}"#,
            "\n",
            r#"{"type":"turn.failed","error":{"message":"exceeded retry limit, last status: 429 Too Many Requests, request id: 19274c08-test"}}"#,
        ));
        let failure = output.terminal_error.unwrap();
        assert_eq!(failure.http_status, Some(429));
        assert_eq!(failure.request_id.as_deref(), Some("19274c08-test"));
        let unsafe_id = parse_codex_jsonl(
            r#"{"type":"turn.failed","error":{"message":"exceeded retry limit, last status: 429 Too Many Requests, request id: private content"}}"#,
        );
        assert!(unsafe_id.terminal_error.unwrap().request_id.is_none());
    }

    #[test]
    fn codex_jsonl_transient_error_is_not_terminal() {
        let stdout = concat!(
            r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"592245"}}"#,
            "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":2}}"#,
            "\n"
        );
        let parsed = parse_codex_jsonl(stdout);
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.errors, vec!["Reconnecting... 1/5"]);
        assert_eq!(parsed.assistant_text, "592245");
    }

    #[test]
    fn generic_json_opencode_shape_skips_tool_output() {
        let stdout = concat!(
            r#"{"type":"step_start","part":{"type":"step-start","id":"prt_start"}}"#,
            "\n",
            r#"{"type":"tool_use","part":{"id":"prt_tool","type":"tool","callID":"call_1","tool":"read","state":{"status":"completed","input":{"filePath":"validator-secret.txt"},"output":"TSV-should-not-appear"}}}"#,
            "\n",
            r#"{"type":"text","part":{"id":"prt_text","type":"text","text":"TSV-fedcba9876543210"}}"#,
            "\n",
            r#"{"type":"step_finish","part":{"type":"step-finish","reason":"stop","tokens":{"input":671,"output":8}}}"#,
            "\n"
        );
        let parsed = parse_generic_json(stdout);
        assert_eq!(parsed.assistant_text, "TSV-fedcba9876543210");
        assert!(!parsed.assistant_text.contains("should-not-appear"));
        assert_eq!(parsed.tool_calls, 1);
        assert_eq!(parsed.tool_results, 1);
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.usage.unwrap().input_tokens, Some(671));
        assert_eq!(parsed.usage.unwrap().output_tokens, Some(8));
    }

    #[test]
    fn generic_json_pi_shape_uses_message_end_and_skips_user_prompt() {
        let stdout = concat!(
            r#"{"type":"session","version":3,"id":"uuid","cwd":"/tmp"}"#,
            "\n",
            r#"{"type":"message_start","message":{"role":"user","content":"What is the code word?"}}"#,
            "\n",
            r#"{"type":"message_end","message":{"role":"user","content":"What is the code word?"}}"#,
            "\n",
            r#"{"type":"message_update","usage":{"input":100,"output":1,"totalTokens":101},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"OBSIDIAN-"}}"#,
            "\n",
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"OBSIDIAN-47"}]}}"#,
            "\n",
            r#"{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"OBSIDIAN-47"}]},"toolResults":[]}"#,
            "\n",
            r#"{"type":"agent_settled","aborted":false}"#,
            "\n"
        );
        let parsed = parse_generic_json(stdout);
        assert_eq!(parsed.assistant_messages, vec!["OBSIDIAN-47"]);
        assert_eq!(parsed.assistant_text, "OBSIDIAN-47");
        assert!(!parsed.assistant_text.contains("What is the code word"));
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.usage.unwrap().input_tokens, Some(100));
        assert_eq!(parsed.usage.unwrap().total_tokens, Some(101));
    }

    #[test]
    fn generic_json_grok_streaming_chunks_and_single_json_document() {
        let streaming = concat!(
            r#"{"type":"text","data":"TSV-01234567"}"#,
            "\n",
            r#"{"type":"text","data":"89abcdef"}"#,
            "\n",
            r#"{"type":"end","stopReason":"end_turn","num_turns":1,"usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}"#,
            "\n"
        );
        let parsed = parse_generic_json(streaming);
        assert_eq!(parsed.assistant_text, "TSV-0123456789abcdef");
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.num_turns, Some(1));
        assert_eq!(parsed.usage.unwrap().total_tokens, Some(12));

        let single = r#"{"text":"592245","stopReason":"end_turn","num_turns":1,"usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}}"#;
        let parsed = parse_generic_json(single);
        assert_eq!(parsed.assistant_text, "592245");
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.usage.unwrap().input_tokens, Some(7));
    }

    #[test]
    fn generic_json_pi_tool_lifecycle_dedupes_and_skips_tool_output() {
        let stdout = concat!(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"toolcall","id":"call_1","toolName":"read","args":{"path":"validator-secret.txt"}}]}}"#,
            "\n",
            r#"{"type":"tool_execution_start","toolCallId":"call_1","toolName":"read","args":{"path":"validator-secret.txt"}}"#,
            "\n",
            r#"{"type":"tool_execution_end","toolCallId":"call_1","toolName":"read","result":{"content":[{"type":"text","text":"SHOULD-NOT-APPEAR"}]},"isError":false}"#,
            "\n",
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"DONE"}]}}"#,
            "\n",
            r#"{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"DONE"}]},"toolResults":[{"role":"toolResult","toolCallId":"call_1","content":[{"type":"text","text":"SHOULD-NOT-APPEAR"}],"isError":false}]}"#,
            "\n",
            r#"{"type":"agent_settled","aborted":false}"#,
            "\n"
        );
        let parsed = parse_generic_json(stdout);
        assert_eq!(parsed.assistant_text, "DONE");
        assert!(!parsed.assistant_text.contains("SHOULD-NOT-APPEAR"));
        assert_eq!(parsed.tool_calls, 1);
        assert_eq!(parsed.tool_results, 1);
        assert!(parsed.has_terminal_event);
    }

    #[test]
    fn generic_json_pi_stream_fallback_prefers_text_end_over_deltas() {
        let stdout = concat!(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"OBSIDIAN-"}}"#,
            "\n",
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"4"}}"#,
            "\n",
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":0,"content":"OBSIDIAN-47"}}"#,
            "\n",
            r#"{"type":"agent_settled","aborted":false}"#,
            "\n"
        );
        let parsed = parse_generic_json(stdout);
        assert_eq!(parsed.assistant_text, "OBSIDIAN-47");
        assert!(parsed.has_terminal_event);
    }

    #[test]
    fn generic_json_error_event_is_diagnostic_not_answer() {
        let stdout = concat!(
            r#"{"type":"error","error":{"name":"APIError","data":{"message":"Rate limit exceeded","statusCode":429}}}"#,
            "\n"
        );
        let parsed = parse_generic_json(stdout);
        assert_eq!(parsed.errors, vec!["Rate limit exceeded"]);
        assert!(parsed.assistant_text.is_empty());
        assert!(parsed.has_terminal_event);
    }

    #[test]
    fn generic_json_freehand_events_expose_answer_tool_usage_and_terminal() {
        let stdout = concat!(
            "{\"type\":\"session\",\"schema\":1,\"id\":\"s\",\"version\":\"0.1.5\"}\n",
            "{\"type\":\"model_call\",\"turn\":1}\n",
            "{\"type\":\"tool_start\",\"name\":\"bash\",\"args\":{\"command\":\"cat validator-secret.txt\"}}\n",
            "{\"type\":\"tool_end\",\"name\":\"bash\",\"result\":\"TSV-X\\n[exit 0]\"}\n",
            "{\"type\":\"model_call\",\"turn\":2}\n",
            "{\"type\":\"text\",\"delta\":\"TSV\"}\n",
            "{\"type\":\"text\",\"delta\":\"-X\"}\n",
            "{\"type\":\"result\",\"status\":\"done\",\"summary\":\"TSV-X\",\"model\":\"fake-model\",\"usage\":{\"model_calls\":2,\"tool_calls\":1,\"input_tokens\":6,\"output_tokens\":4}}\n",
        );
        let parsed = parse_generic_json(stdout);
        assert_eq!(parsed.final_answer(), "TSV-X");
        assert_eq!(parsed.tool_calls, 1);
        assert_eq!(parsed.tool_results, 1);
        assert!(parsed.has_terminal_event);
        assert_eq!(parsed.model.as_deref(), Some("fake-model"));
        let usage = parsed.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(6));
        assert_eq!(usage.output_tokens, Some(4));
    }

    #[test]
    fn generic_json_tolerates_bad_lines_and_reports_total_parse_failure() {
        let mixed = concat!(
            "not-json\n",
            r#"{"type":"text","part":{"type":"text","id":"p1","text":"OK"}}"#,
            "\n"
        );
        let parsed = parse_generic_json(mixed);
        assert_eq!(parsed.malformed_lines, 1);
        assert!(parsed.parse_error.is_none());
        assert_eq!(parsed.assistant_text, "OK");

        let parsed = parse_generic_json("not-json\n{bad\n");
        assert_eq!(parsed.malformed_lines, 2);
        assert_eq!(
            parsed.parse_error.as_deref(),
            Some("no valid JSON event objects")
        );
        assert!(parsed.assistant_text.is_empty());

        assert_eq!(parse_generic_json(""), ParsedOutput::default());
    }

    #[test]
    fn plain_text_uses_stdout_verbatim() {
        let parsed = parse_plain_text("  592,245\n");
        assert_eq!(parsed.assistant_text, "  592,245\n");
        assert!(!parsed.has_terminal_event);
        assert_eq!(parsed.final_answer(), "592,245");

        assert_eq!(parse_plain_text(""), ParsedOutput::default());
    }

    #[test]
    fn parse_output_dispatches_and_rejects_unknown_format() {
        let parsed = parse_output(FORMAT_PLAIN_TEXT, "OK");
        assert_eq!(parsed.assistant_text, "OK");
        let unknown = parse_output("not-a-format", "OK");
        assert_eq!(
            unknown.parse_error.as_deref(),
            Some("unknown output format: not-a-format")
        );
        assert!(unknown.assistant_text.is_empty());
    }

    #[test]
    fn answer_helpers_normalize_for_scenarios() {
        assert_eq!(extract_final_answer("  hello\n\tworld  "), "hello world");
        assert!(answer_contains_digits("The answer is 592,245.\n", "592245"));
        assert!(answer_contains_digits("592\n245", "592245"));
        assert!(!answer_contains_digits("592244", "592245"));
        assert!(!answer_contains_digits("592245", ""));
        assert!(answer_contains_token(
            "  TSV-0123456789abcdef\n",
            "TSV-0123456789abcdef"
        ));
        assert!(answer_contains_token(
            "The word is OBSIDIAN-47.",
            "OBSIDIAN-47"
        ));
        assert!(!answer_contains_token("obsidian-47", "OBSIDIAN-47"));
        assert!(!answer_contains_token("OBSIDIAN-47", ""));
    }
}
