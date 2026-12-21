//! Seed data: agent and provider presets, written only into an empty database (S1.5).

use crate::models::{OutputFormat, Protocol};
use anyhow::Result;
use rusqlite::Connection;

struct AgentPreset {
    key: &'static str,
    name: &'static str,
    client_family: &'static str,
    router_agent_key: &'static str,
    protocol: Protocol,
    binary_path: &'static str,
    args_template: &'static str,
    continue_template: &'static str,
    env_template: &'static str,
    files_template: &'static str,
    output_format: OutputFormat,
    sort_order: i64,
}

const CLAUDE_ENV: &str = r#"ANTHROPIC_BASE_URL={{base_url}}
ANTHROPIC_AUTH_TOKEN={{api_key}}
ANTHROPIC_MODEL={{model}}
ANTHROPIC_DEFAULT_HAIKU_MODEL={{model}}
CLAUDE_CODE_SUBAGENT_MODEL={{model}}
DISABLE_AUTOUPDATER=1
DISABLE_TELEMETRY=1
CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
"#;

const CLAUDE_ARGS: &str = r#"-p {{prompt}}
--output-format stream-json
--verbose
--model {{model}}
--allowedTools Read
--max-turns 6
"#;

const CLAUDE_CONTINUE: &str = r#"--continue
-p {{prompt}}
--output-format stream-json
--verbose
--model {{model}}
--allowedTools Read
--max-turns 6
"#;

const CODEX_ENV: &str = r#"CODEX_HOME={{home}}/.codex
TOKENSWITCH_API_KEY={{api_key}}
"#;

const CODEX_FILES: &str = r#"@@ ~/.codex/config.toml
model_provider = "tokenswitch"
model = "{{model}}"

[model_providers.tokenswitch]
name = "TokenSwitch"
base_url = "{{openai_base_url}}"
env_key = "TOKENSWITCH_API_KEY"
wire_api = "responses"
"#;

const CODEX_ARGS: &str = r#"exec
--json
--skip-git-repo-check
--sandbox read-only
--config approval_policy="never"
--config tools.web_search=false
--model {{model}}
{{prompt}}
"#;

const CODEX_CONTINUE: &str = r#"exec
--json
--skip-git-repo-check
--sandbox read-only
--config approval_policy="never"
--config tools.web_search=false
--model {{model}}
resume
--last
{{prompt}}
"#;

const OPENCODE_ENV: &str = r#"TOKENSWITCH_API_KEY={{api_key}}
"#;

const OPENCODE_FILES: &str = r#"@@ ~/.config/opencode/opencode.json
{
  "$schema": "https://opencode.ai/config.json",
  "autoupdate": false,
  "provider": {
    "tokenswitch": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "TokenSwitch",
      "options": {
        "baseURL": "{{openai_base_url}}",
        "apiKey": "{env:TOKENSWITCH_API_KEY}"
      },
      "models": { "{{model}}": { "name": "{{model}}" } }
    }
  }
}
"#;

const OPENCODE_ARGS: &str = r#"run
--format json
--model tokenswitch/{{model}}
{{prompt}}
"#;

const OPENCODE_CONTINUE: &str = r#"run
--continue
--format json
--model tokenswitch/{{model}}
{{prompt}}
"#;

const PI_ENV: &str = r#"PI_CODING_AGENT_DIR={{home}}/.pi/agent
PI_API_KEY={{api_key}}
"#;

const PI_FILES: &str = r#"@@ ~/.pi/agent/models.json
{
  "providers": {
    "tokenswitch": {
      "baseUrl": "{{openai_base_url}}",
      "api": "openai-completions",
      "apiKey": "$PI_API_KEY",
      "models": [ { "id": "{{model}}" } ]
    }
  }
}
"#;

const PI_ARGS: &str = r#"--print
--mode json
--provider tokenswitch
--model {{model}}
{{prompt}}
"#;

const PI_CONTINUE: &str = r#"--continue
--print
--mode json
--provider tokenswitch
--model {{model}}
{{prompt}}
"#;

const CODEBUDDY_ENV: &str = r#"CODEBUDDY_BASE_URL={{openai_base_url}}
CODEBUDDY_API_KEY={{api_key}}
CODEBUDDY_IS_SANDBOX=1
"#;

const CODEBUDDY_ARGS: &str = r#"-p {{prompt}}
--output-format stream-json
--model {{model}}
--tools Read
"#;

const CODEBUDDY_CONTINUE: &str = r#"-c
-p {{prompt}}
--output-format stream-json
--model {{model}}
--tools Read
"#;

const GROK_ENV: &str = r#"GROK_MODELS_BASE_URL={{openai_base_url}}
XAI_API_KEY={{api_key}}
GROK_DEFAULT_MODEL={{model}}
"#;

const GROK_ARGS: &str = r#"-p {{prompt}}
--output-format streaming-json
--model {{model}}
--max-turns 6
"#;

const GROK_CONTINUE: &str = r#"-c
-p {{prompt}}
--output-format streaming-json
--model {{model}}
--max-turns 6
"#;

const FREEHAND_ENV: &str = r#"TOKENSWITCH_API_KEY={{api_key}}
FREEHAND_HOME={{home}}/.freehand
"#;

const FREEHAND_ARGS: &str = r#"--provider openai-responses
--api-base {{openai_base_url}}
--api-key-env TOKENSWITCH_API_KEY
--model {{model}}
--json
-p {{prompt}}
"#;

const FREEHAND_CONTINUE: &str = r#"--provider openai-responses
--api-base {{openai_base_url}}
--api-key-env TOKENSWITCH_API_KEY
--model {{model}}
--json
--continue
-p {{prompt}}
"#;

/// Recognize the complete stored preset including resume. An edited template
/// must never be overwritten or executed as a reviewed CLI configuration.
pub(crate) fn zen_preset_app(agent: &crate::models::Agent) -> Option<&'static str> {
    let preset = agent_presets().into_iter().find(|p| {
        Some(p.key) == agent.preset_key.as_deref()
            && p.protocol == agent.protocol
            && p.output_format == agent.output_format
            && p.args_template == agent.args_template
            && p.continue_template == agent.continue_template
            && p.env_template == agent.env_template
            && p.files_template == agent.files_template
    })?;
    match preset.key {
        "codex" => Some("codex"),
        "claude-code" => Some("claude"),
        _ => None,
    }
}

fn agent_presets() -> Vec<AgentPreset> {
    vec![
        AgentPreset {
            key: "claude-code",
            name: "Claude Code",
            client_family: "claude-code",
            router_agent_key: "claude-code",
            protocol: Protocol::Messages,
            binary_path: "/usr/local/bin/claude",
            args_template: CLAUDE_ARGS,
            continue_template: CLAUDE_CONTINUE,
            env_template: CLAUDE_ENV,
            files_template: "",
            output_format: OutputFormat::ClaudeStreamJson,
            sort_order: 10,
        },
        AgentPreset {
            key: "codex",
            name: "Codex",
            client_family: "codex",
            router_agent_key: "codex",
            protocol: Protocol::Responses,
            binary_path: "/usr/local/bin/codex",
            args_template: CODEX_ARGS,
            continue_template: CODEX_CONTINUE,
            env_template: CODEX_ENV,
            files_template: CODEX_FILES,
            output_format: OutputFormat::CodexJsonl,
            sort_order: 20,
        },
        AgentPreset {
            key: "opencode",
            name: "OpenCode",
            client_family: "opencode",
            router_agent_key: "opencode",
            protocol: Protocol::Chat,
            binary_path: "/usr/local/bin/opencode",
            args_template: OPENCODE_ARGS,
            continue_template: OPENCODE_CONTINUE,
            env_template: OPENCODE_ENV,
            files_template: OPENCODE_FILES,
            output_format: OutputFormat::GenericJson,
            sort_order: 30,
        },
        AgentPreset {
            key: "pi",
            name: "Pi",
            client_family: "pi",
            router_agent_key: "pi",
            protocol: Protocol::Chat,
            binary_path: "/usr/local/bin/pi",
            args_template: PI_ARGS,
            continue_template: PI_CONTINUE,
            env_template: PI_ENV,
            files_template: PI_FILES,
            output_format: OutputFormat::GenericJson,
            sort_order: 40,
        },
        AgentPreset {
            key: "codebuddy",
            name: "CodeBuddy",
            client_family: "codebuddy",
            router_agent_key: "codebuddy",
            protocol: Protocol::Chat,
            binary_path: "/usr/local/bin/codebuddy",
            args_template: CODEBUDDY_ARGS,
            continue_template: CODEBUDDY_CONTINUE,
            env_template: CODEBUDDY_ENV,
            files_template: "",
            output_format: OutputFormat::ClaudeStreamJson,
            sort_order: 50,
        },
        AgentPreset {
            key: "grok",
            name: "Grok",
            client_family: "grok",
            router_agent_key: "grok",
            protocol: Protocol::Responses,
            binary_path: "/usr/local/bin/grok",
            args_template: GROK_ARGS,
            continue_template: GROK_CONTINUE,
            env_template: GROK_ENV,
            files_template: "",
            output_format: OutputFormat::GenericJson,
            sort_order: 60,
        },
        AgentPreset {
            key: "freehand",
            name: "Freehand",
            client_family: "freehand",
            router_agent_key: "freehand",
            protocol: Protocol::Responses,
            binary_path: "/usr/local/bin/freehand",
            args_template: FREEHAND_ARGS,
            continue_template: FREEHAND_CONTINUE,
            env_template: FREEHAND_ENV,
            files_template: "",
            output_format: OutputFormat::GenericJson,
            sort_order: 70,
        },
    ]
}

struct ProviderPreset {
    key: &'static str,
    name: &'static str,
    name_en: &'static str,
    provider_type: &'static str,
    family_id: &'static str,
    sort_order: i64,
}

fn provider_presets() -> Vec<ProviderPreset> {
    vec![
        ProviderPreset {
            key: "devin",
            name: "Devin",
            name_en: "Devin",
            provider_type: "devin_oauth",
            family_id: "family.devin_oauth",
            sort_order: 10,
        },
        ProviderPreset {
            key: "codebuddy",
            name: "CodeBuddy",
            name_en: "CodeBuddy",
            provider_type: "codebuddy_oauth",
            family_id: "family.codebuddy_oauth",
            sort_order: 20,
        },
        ProviderPreset {
            key: "workbuddy",
            name: "WorkBuddy",
            name_en: "WorkBuddy",
            provider_type: "workbuddy_oauth",
            family_id: "family.workbuddy_oauth",
            sort_order: 30,
        },
        ProviderPreset {
            key: "opencode-zen",
            name: "OpenCode Zen",
            name_en: "OpenCode Zen",
            provider_type: "opencode_zen",
            family_id: "family.opencode_zen",
            sort_order: 40,
        },
        ProviderPreset {
            key: "claude-oauth",
            name: "Anthropic",
            name_en: "Anthropic",
            provider_type: "claude_oauth",
            family_id: "family.claude_oauth",
            sort_order: 50,
        },
        ProviderPreset {
            key: "codex-oauth",
            name: "OpenAI",
            name_en: "OpenAI",
            provider_type: "codex_oauth",
            family_id: "family.openai_oauth",
            sort_order: 60,
        },
    ]
}

pub(crate) fn insert_missing_agents(tx: &Connection, now: i64) -> Result<usize> {
    let mut count = 0;
    for a in agent_presets() {
        count+=tx.execute(
            "INSERT INTO agents (key, name, client_family, router_agent_key, protocol, preset_key,
              binary_path, args_template, continue_template, env_template, files_template,
              output_format, sort_order, enabled, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,0,?14,?14) ON CONFLICT(key) DO NOTHING",
            rusqlite::params![
                a.key,
                a.name,
                a.client_family,
                a.router_agent_key,
                a.protocol.as_str(),
                a.key,
                a.binary_path,
                a.args_template,
                a.continue_template,
                a.env_template,
                a.files_template,
                a.output_format.as_str(),
                a.sort_order,
                now,
            ],
        )?;
    }
    Ok(count)
}

/// Write presets when the agents and providers tables are both empty.
/// Environments are never seeded, per §8.1.
pub fn seed_if_empty(conn: &Connection, now: i64) -> Result<bool> {
    let agent_count: i64 = conn.query_row("SELECT COUNT(*) FROM agents", [], |r| r.get(0))?;
    let provider_count: i64 = conn.query_row("SELECT COUNT(*) FROM providers", [], |r| r.get(0))?;
    if agent_count > 0 || provider_count > 0 {
        return Ok(false);
    }
    let tx = conn.unchecked_transaction()?;
    insert_missing_agents(&tx, now)?;
    for p in provider_presets() {
        tx.execute(
            "INSERT INTO providers (key, name, name_en, provider_type, family_id, icon, sort_order, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8)",
            rusqlite::params![p.key, p.name, p.name_en, p.provider_type, p.family_id, p.key, p.sort_order, now],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

/// Materialize default settings rows when the settings table is empty.
/// Scheduler and other background modules rely on being able to update rows in place.
pub fn seed_settings_if_empty(conn: &Connection) -> Result<bool> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM settings", [], |r| r.get(0))?;
    if count > 0 {
        return Ok(false);
    }
    let d = crate::models::Settings::default();
    let rows: Vec<(String, String)> = vec![
        ("concurrency".into(), d.concurrency.to_string()),
        (
            "default_scenarios".into(),
            d.default_scenarios
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(","),
        ),
        ("retry_on_error".into(), d.retry_on_error.to_string()),
        (
            "retry_backoff_secs".into(),
            d.retry_backoff_secs.to_string(),
        ),
        (
            "daily_invocation_budget".into(),
            d.daily_invocation_budget.to_string(),
        ),
        ("paused".into(), d.paused.to_string()),
        ("stale_after_days".into(), d.stale_after_days.to_string()),
        ("keep_sandboxes".into(), d.keep_sandboxes.clone()),
        (
            "artifact_retention_days".into(),
            d.artifact_retention_days.to_string(),
        ),
        ("min_free_disk_mb".into(), d.min_free_disk_mb.to_string()),
        ("public_base_url".into(), d.public_base_url.clone()),
        ("default_public_env".into(), d.default_public_env.clone()),
        (
            "public_show_models".into(),
            d.public_show_models.to_string(),
        ),
        (
            "display_utc_offset_minutes".into(),
            d.display_utc_offset_minutes.to_string(),
        ),
        ("embed_default_lang".into(), d.embed_default_lang.clone()),
        (
            "embed_frame_ancestors".into(),
            d.embed_frame_ancestors.clone(),
        ),
        (
            "public_rate_limit_per_min".into(),
            d.public_rate_limit_per_min.to_string(),
        ),
        ("schedule".into(), d.schedule.clone()),
        (
            "auto_run_on_version_change".into(),
            d.auto_run_on_version_change.to_string(),
        ),
        (
            "version_check_interval_mins".into(),
            d.version_check_interval_mins.to_string(),
        ),
        ("webhook_url".into(), d.webhook_url.clone()),
        ("contract_source_url".into(), d.contract_source_url.clone()),
    ];
    let tx = conn.unchecked_transaction()?;
    for (k, v) in rows {
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)",
            rusqlite::params![k, v],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn seeds_empty_db_once() {
        let db = Db::open_memory().unwrap();
        db.with(|c| {
            assert!(seed_if_empty(c, 1)?);
            let n: i64 = c.query_row("SELECT COUNT(*) FROM agents", [], |r| r.get(0))?;
            assert_eq!(n, 7);
            let m: i64 = c.query_row("SELECT COUNT(*) FROM providers", [], |r| r.get(0))?;
            assert_eq!(m, 6);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn does_not_reseed_nonempty_db() {
        let db = Db::open_memory().unwrap();
        db.with(|c| {
            assert!(seed_if_empty(c, 1)?);
            c.execute(
                "UPDATE agents SET args_template='custom' WHERE key='pi'",
                [],
            )?;
            assert!(!seed_if_empty(c, 2)?);
            let t: String =
                c.query_row("SELECT args_template FROM agents WHERE key='pi'", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(t, "custom");
            Ok(())
        })
        .unwrap();
    }
}
