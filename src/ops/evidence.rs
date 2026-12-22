use super::*;
use crate::{
    db::Db,
    runner::{
        executor::RunOutcome,
        redact::{redact_text, safe_command_display},
        template::RenderedCommand,
    },
};
use hmac::{Hmac, Mac};
pub(crate) fn fingerprint(c: &Connection, key: &str) -> Result<String> {
    let salt: Vec<u8> = c.query_row("SELECT salt FROM ops_secret", [], |r| r.get(0))?;
    let mut h = Hmac::<Sha256>::new_from_slice(&salt)?;
    h.update(key.as_bytes());
    Ok(hex::encode(h.finalize().into_bytes()))
}
pub(crate) fn endpoint(base: &str) -> Option<String> {
    let u = url::Url::parse(base).ok()?;
    let mut origin = u.origin().ascii_serialization();
    if u.path().trim_end_matches('/').ends_with("/v1") {
        origin.push_str("/v1")
    }
    Some(origin)
}
// Only synthetic test output is exportable. Cover common structured forms
// in addition to the executor's literal secret list.
fn sanitize(text: &str, secrets: &[String]) -> String {
    use std::sync::OnceLock;
    static SENSITIVE: OnceLock<regex::Regex> = OnceLock::new();
    let fields=SENSITIVE.get_or_init(||regex::Regex::new(
        r#"(?i)(?:api[_-]?key|access[_-]?token|password|authorization|cookie|secret)["']?\s*[:=]\s*["']?[^"'\r\n,}]+|https?://[^/\s]+@|[?&][^#\s"']+"#
    ).unwrap());
    fields
        .replace_all(&redact_text(text, secrets), "***")
        .into_owned()
}

fn events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| {
            let event: Value = serde_json::from_str(line).ok()?;
            let kind = event["type"].as_str()?;
            let part = event
                .get("part")
                .or_else(|| event.get("item"))
                .unwrap_or(&event);
            let mut v = json!({"type":kind.chars().take(64).collect::<String>()});
            if kind.contains("tool") || part["type"] == "tool" || part["type"] == "function_call" {
                let input = part
                    .pointer("/state/input")
                    .or_else(|| part.get("input"))
                    .or_else(|| part.get("arguments"));
                let result = part.pointer("/state/output").or_else(|| part.get("output"));
                let excerpt = |data: &Value| data.to_string().chars().take(512).collect::<String>();
                v["tool"] = json!({"name":part.get("tool").or_else(||part.get("name")).map(excerpt),
                "arguments":input.map(excerpt),"result":result.map(excerpt),
                "start":part.pointer("/state/time/start").and_then(Value::as_i64),
                "end":part.pointer("/state/time/end").and_then(Value::as_i64)});
            }
            Some(v)
        })
        .take(64)
        .collect()
}
pub(crate) struct Recorder {
    pub db: Arc<Db>,
    pub job: String,
    pub attempt: String,
    pub binary: String,
    pub secrets: Vec<String>,
    pub capture: &'static str,
    pub timeout: u64,
}
impl Recorder {
    pub fn start(&self, turn: u32, rendered: &RenderedCommand, argv: &[String]) -> Result<()> {
        let command = std::iter::once(self.binary.clone())
            .chain(argv.iter().cloned())
            .map(|arg| sanitize(&arg, &self.secrets))
            .collect::<Vec<_>>();
        let mut config = json!({});
        for file in &rendered.files {
            if let Ok(v) = serde_json::from_str::<Value>(&file.content) {
                if let Some(provider) = v.pointer("/provider/tokenswitch") {
                    let base = provider
                        .pointer("/options/baseURL")
                        .and_then(Value::as_str)
                        .and_then(endpoint);
                    config = json!({"base_url":base,"api_key_env":"TOKENSWITCH_API_KEY",
                        "models":provider.get("models").and_then(Value::as_object)
                            .map(|m|m.keys().map(|k|sanitize(k,&self.secrets)).collect::<Vec<_>>())});
                }
            }
        }
        let evidence = json!({
            "turn":turn,"stage":"starting","argv":command,
            "command":safe_command_display(&command,&self.secrets),
            "workdir":"$WORKDIR","capture":self.capture,"timeout_ms":self.timeout,
            "environment_names":rendered.env.iter().map(|(k,_)|k).collect::<Vec<_>>(),
            "config_files":rendered.files.len(),"config":config,"started_at":now()
        });
        self.db.with(|c| {
            verify(c, &self.job)?;
            c.execute(
                "INSERT INTO ops_turns(id,attempt,turn,evidence) VALUES(?1,?2,?3,?4)",
                params![
                    format!("{}-{turn}", self.attempt),
                    self.attempt,
                    turn,
                    evidence.to_string()
                ],
            )?;
            Ok(())
        })
    }
    pub fn end(&self, o: &RunOutcome) -> Result<()> {
        let id = format!("{}-{}", self.attempt, o.turn);
        let clean = |s: &str| {
            sanitize(s, &self.secrets)
                .chars()
                .take(2048)
                .collect::<String>()
        };
        let mut info = json!({
            "stage":if o.spawn_error.is_some(){"spawn_failed"}else{"finished"},
            "exit_code":o.exit_code,"signal":o.signal,"cancelled":o.cancelled,
            "timed_out":o.timed_out,"duration_ms":o.duration_ms,"finished_at":now(),
            "session_ref":o.session_ref.as_ref().map(digest),
            "assistant":clean(&o.parsed.final_answer()),"tool_calls":o.parsed.tool_calls,
            "tool_results":o.parsed.tool_results,"malformed_lines":o.parsed.malformed_lines,
            "terminal_event":o.parsed.has_terminal_event,"cli_model":o.parsed.model.as_deref().map(clean),
            "input_tokens":o.usage.and_then(|u|u.input_tokens),"output_tokens":o.usage.and_then(|u|u.output_tokens)
        });
        let mut artifacts = vec![];
        for (name, bytes, total, truncated) in [
            (
                "stdout",
                &o.stdout_raw,
                o.stdout_total_bytes,
                o.stdout_truncated,
            ),
            (
                "stderr",
                &o.stderr_raw,
                o.stderr_total_bytes,
                o.stderr_truncated,
            ),
        ] {
            let mut stream = json!({"total_bytes":total,"captured_bytes":bytes.len(),"truncated":truncated,"state":"unavailable"});
            if let Some(text) = std::str::from_utf8(bytes)
                .ok()
                .filter(|v| !v.contains('\0'))
            {
                let mut safe = sanitize(text, &self.secrets);
                if truncated {
                    // At a capture boundary an incomplete secret cannot match literally.
                    let cut = safe.len().saturating_sub(
                        self.secrets
                            .iter()
                            .map(String::len)
                            .max()
                            .unwrap_or(0)
                            .max(512),
                    );
                    safe.truncate(safe.floor_char_boundary(cut));
                }
                if name == "stdout" {
                    info["events"] = json!(events(&safe));
                }
                stream["export_bytes"] = json!(safe.len());
                let aid = uuid::Uuid::new_v4().to_string();
                stream["artifact_id"] = json!(aid);
                stream["excerpt"] = json!(safe.chars().take(2048).collect::<String>());
                stream["redacted"] = json!(safe != text);
                stream["state"] = json!(if o.spawn_error.is_some() {
                    "not_started"
                } else if total == 0 {
                    "empty"
                } else {
                    "captured"
                });
                artifacts.push((aid, name, safe.into_bytes()));
            }
            info[name] = stream;
        }
        self.db.with(|c| {
            let tx =
                rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
            let expires = now()
                + store::load_settings(&tx)?
                    .artifact_retention_days
                    .clamp(1, 7)
                    * 86400000;
            for (aid, name, bytes) in artifacts {
                tx.execute(
                    "INSERT INTO ops_artifacts VALUES(?1,?2,?3,?4,?5)",
                    params![aid, id, name, bytes, expires],
                )?;
            }
            tx.execute(
                "UPDATE ops_turns SET evidence=json_patch(evidence,?1) WHERE id=?2",
                params![info.to_string(), id],
            )?;
            tx.execute(
                "UPDATE ops_jobs SET version=version+1,updated=?1 WHERE id=?2",
                params![now(), self.job],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sanitize_url_and_credentials() {
        let raw =
            r#"https://user:pass@local/v1?x=private {"access_token":"sensitive"} tsdiag_123456789"#;
        let safe = sanitize(raw, &[]);
        for secret in ["user:pass", "private", "sensitive", "123456789"] {
            assert!(!safe.contains(secret));
        }
    }
}
