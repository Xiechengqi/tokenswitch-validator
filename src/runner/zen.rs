//! Sandboxed recommended configuration for a single authorized Zen Share.
//! The orchestrator bounds retries for both modes of the built-in Codex preset.
use super::template::CommandTemplates;
use anyhow::{ensure, Context, Result};
use reqwest::{Client, Url};
use serde_json::Value;
use std::time::Duration;

pub struct Scope<'a> {
    pub router: &'a str,
    pub base: &'a str,
    pub share: &'a str,
    pub provider: &'a str,
    pub app: &'a str,
    pub model: &'a str,
    pub version: &'a str,
}

impl Scope<'_> {
    fn catalog(&self) -> Result<Url> {
        let router = Url::parse(self.router)?;
        let mut url = Url::parse(self.base)?;
        ensure!(
            router.scheme() == "https"
                && url.scheme() == "https"
                && url
                    .domain()
                    .zip(router.domain())
                    .is_some_and(|(host, domain)| host.ends_with(&format!(".{domain}")))
                && url.port_or_known_default() == router.port_or_known_default()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "Zen Share 地址不在当前 Router 域下"
        );
        ensure!(
            !self.share.is_empty()
                && !self.provider.is_empty()
                && matches!(self.app, "codex" | "claude"),
            "缺少当前 App 的 Share 绑定，请同步 Router"
        );
        url.set_path("/v1/models");
        url.query_pairs_mut()
            .append_pair("app", self.app)
            .append_pair("expectedShareId", self.share)
            .append_pair("expectedProviderId", self.provider);
        Ok(url)
    }

    fn profile(&self, body: &Value) -> Result<Profile> {
        // The Client can serve stale catalogs on refresh failure. Check
        // cached responses against its eight minute window at preflight.
        let fetched = body["fetchedAtMs"].as_i64().context("缺少 Zen 目录时间")?;
        let age = crate::util::now_millis().saturating_sub(fetched);
        ensure!(
            body["source"] == "opencode_zen_live_model_catalog"
                && body["stale"] == false
                && (-30_000..480_000).contains(&age),
            "Zen 目录过期或来源无效"
        );
        let claude = self.app == "claude";
        let group = &body[if claude { "claudeCode" } else { "codexCli" }];
        let models = group["models"].as_array().context("缺少 Zen CLI 目录")?;
        let fixed = group["fixed"].as_bool().context("缺少 Zen 绑定策略")?;
        ensure!(
            models.len() <= 512 && (!fixed || models.len() == 1),
            "Zen 固定模型不可用或目录异常"
        );
        ensure!(
            !self.model.is_empty()
                && self.model.len() <= 256
                && self
                    .model
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.:/-".contains(&c)),
            "无效的 Zen 模型"
        );
        let mut matches = models.iter().filter(|m| m["id"] == self.model);
        let model = matches
            .next()
            .context("模型已移除、受限或没有可用的 CLI 档位")?;
        ensure!(matches.next().is_none(), "Zen 模型目录存在重复条目");
        let effort = model["effort"].as_str().context("未声明推理档位")?;
        ensure!(
            matches!(effort, "low" | "medium" | "high" | "xhigh" | "max")
                || (!claude && effort == "minimal"),
            "不支持的 Zen 推理档位"
        );
        let mut data = body["data"]
            .as_array()
            .context("缺少 Share 模型列表")?
            .iter()
            .filter(|m| m["id"] == self.model);
        let row = data.next().context("Zen 模型不在当前 Share 的可用范围内")?;
        ensure!(
            data.next().is_none()
                && row["supportsTools"] == true
                && row["reasoningEfforts"]
                    .as_array()
                    .is_some_and(|menu| menu.iter().any(|v| v == effort)),
            "Zen 模型缺少工具能力或推理档位不匹配"
        );
        let context = row["contextWindow"].as_u64().filter(|n| *n > 0);
        let output = row["maxOutputTokens"].as_u64().filter(|n| *n > 0);
        let limit = if claude {
            let limit = model["maxOutputTokens"]
                .as_u64()
                .filter(|n| *n > 0)
                .context("缺少有效的 Claude 输出上限")?;
            Some(
                limit
                    .min(output.context("缺少 Zen 模型输出上限")?)
                    .min(32000),
            )
        } else {
            None
        };
        Ok(Profile {
            effort: effort.to_owned(),
            limit,
            context,
            output,
        })
    }

    async fn read(&self, client: &Client, url: Url, key: &str) -> Result<Value> {
        let mut req = client
            .get(url)
            .bearer_auth(key)
            .header("cache-control", "no-store");
        if self.app == "claude" {
            req = req.header("anthropic-version", "2023-06-01");
        }
        let mut response = req
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Zen 目录请求失败"))?;
        ensure!(
            response.status() != 409,
            "Zen Share 或 App 绑定已变化，请同步 Router"
        );
        ensure!(
            response.status().is_success(),
            "Zen 目录返回 HTTP {}",
            response.status().as_u16()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Zen 目录读取失败"))?
        {
            ensure!(bytes.len() + chunk.len() <= 2 * 1024 * 1024, "Zen 目录过大");
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).context("Zen 目录格式无效")
    }

    pub async fn configure(&self, key: &str, templates: &mut CommandTemplates) -> Result<()> {
        ensure!(
            !key.is_empty() && !self.version.is_empty(),
            "缺少 Share 密钥或 CLI 版本"
        );
        let mut url = self.catalog()?;
        let client = Client::builder()
            .timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let profile = self.profile(&self.read(&client, url.clone(), key).await?)?;
        let query = url.query().unwrap_or_default().to_owned();
        if self.app == "codex" {
            url.query_pairs_mut()
                .append_pair("client_version", self.version);
            let native = self.read(&client, url, key).await?;
            profile.check_manifest(&native, self.model)?;
        }
        profile.apply(templates, &query);
        Ok(())
    }
}

struct Profile {
    effort: String,
    limit: Option<u64>,
    context: Option<u64>,
    output: Option<u64>,
}

impl Profile {
    fn check_manifest(&self, native: &Value, model: &str) -> Result<()> {
        let mut entries = native["models"]
            .as_array()
            .context("缺少 Codex 原生模型目录")?
            .iter()
            .filter(|v| v["slug"] == model);
        let row = entries.next().context("Codex 原生目录未列出绑定模型")?;
        ensure!(
            entries.next().is_none()
                && row["default_reasoning_level"] == self.effort
                && row["supported_reasoning_levels"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|level| level["effort"] == self.effort))
                && row["shell_type"] == "shell_command"
                && self.context.is_some()
                && row["context_window"].as_u64() == self.context
                && row["max_output_tokens"].as_u64() == self.output,
            "Codex 目录的推理档位、工具或上下文与 Zen 不一致"
        );
        Ok(())
    }

    fn apply(&self, templates: &mut CommandTemplates, query: &str) {
        if let Some(limit) = self.limit {
            templates.env.push_str(concat!(
                "ANTHROPIC_DEFAULT_SONNET_MODEL={{model}}\n",
                "ANTHROPIC_DEFAULT_OPUS_MODEL={{model}}\n",
                "CLAUDE_CODE_DISABLE_THINKING=1\n",
                "ENABLE_TOOL_SEARCH=false\n",
            ));
            templates
                .env
                .push_str(&format!("CLAUDE_CODE_MAX_OUTPUT_TOKENS={limit}\n"));
            for args in [&mut templates.args, &mut templates.continue_args] {
                args.push_str(&format!("--effort {}\n", self.effort));
            }
        } else {
            for args in [&mut templates.args, &mut templates.continue_args] {
                *args = args.replace("--config tools.web_search=false\n", "");
            }
            let top = format!(
                "web_search = \"disabled\"\n\
                 model_reasoning_effort = \"{}\"\n\
                 model_reasoning_summary = \"auto\"\n\
                 model_verbosity = \"medium\"\n",
                self.effort
            );
            templates.files = templates.files.replacen(
                "[model_providers.tokenswitch]",
                &(top + "[model_providers.tokenswitch]"),
                1,
            );
            templates.files.push_str("requires_openai_auth = false\nsupports_websockets = false\nmodel_catalog_url = \"{{openai_base_url}}/models?");
            templates.files.push_str(query);
            templates.files.push_str("\"\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, runner::template::TemplateContext, seed, store};
    use serde_json::json;

    fn scope(app: &str) -> Scope<'_> {
        Scope {
            router: "https://router.test",
            base: "https://share.router.test",
            app,
            model: "deepseek-v4.1-flash-free",
            version: "0.169.0",
            share: "share-id",
            provider: "app-provider",
        }
    }

    fn directory() -> Value {
        let group = json!({"fixed":true,"models":[{"id":"deepseek-v4.1-flash-free","effort":"high","maxOutputTokens":64000}]});
        json!({"source":"opencode_zen_live_model_catalog","stale":false,"fetchedAtMs":crate::util::now_millis(),
            "data":[{"id":"deepseek-v4.1-flash-free","supportsTools":true,"reasoningEfforts":["low","high","max"],"contextWindow":200000,"maxOutputTokens":64000}],
            "claudeCode":group,"codexCli":group})
    }

    #[test]
    fn catalog_requires_app_binding_freshness_and_native_metadata() {
        let mut s = scope("codex");
        for origin in [
            "https://router.test",
            "https://share.router.test.evil.test",
            "http://share.router.test",
            "https://name@share.router.test",
            "https://share.router.test:9001",
            "https://share.router.test/config",
        ] {
            s.base = origin;
            assert!(s.catalog().is_err());
        }
        let mut s = scope("codex");
        s.provider = "";
        assert!(s.catalog().is_err());
        let s = scope("codex");
        for change in [
            json!({"stale":true}),
            json!({"fetchedAtMs":crate::util::now_millis()-480000}),
            json!({"fetchedAtMs":crate::util::now_millis()+60000}),
            json!({"data":[]}),
            json!({"source":"other"}),
            json!({"codexCli":{"fixed":true,"models":[]}}),
            json!({"codexCli":{"fixed":false,"models":[{"id":"different","effort":"high"}]}}),
        ] {
            let mut body = directory();
            body.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            assert!(s.profile(&body).is_err());
        }
        let profile = s.profile(&directory()).unwrap();
        let mut native = json!({"models":[{"slug":s.model,"default_reasoning_level":"high","shell_type":"shell_command","context_window":200000,"max_output_tokens":64000,"supported_reasoning_levels":[{"effort":"high"}]}]});
        profile.check_manifest(&native, s.model).unwrap();
        for key in [
            "context_window",
            "max_output_tokens",
            "shell_type",
            "default_reasoning_level",
            "supported_reasoning_levels",
        ] {
            let old = native["models"][0][key].take();
            assert!(profile.check_manifest(&native, s.model).is_err());
            native["models"][0][key] = old;
        }
    }

    #[test]
    fn both_turns_keep_sandbox_arguments_and_only_reviewed_templates_are_configured() {
        use crate::runner::orchestrator::command_templates_from_agent;

        let agents = Db::open_memory()
            .unwrap()
            .with(|conn| {
                seed::seed_if_empty(conn, 1)?;
                store::list_agents(conn)
            })
            .unwrap();
        let mut count = 0;
        for mut agent in agents {
            let Some(app) = seed::zen_preset_app(&agent) else {
                continue;
            };
            count += 1;
            let s = scope(app);
            let mut templates = command_templates_from_agent(&agent, true);
            let mut expected = command_templates_from_agent(&agent, false);
            assert_eq!(expected.files, agent.files_template);
            if app == "codex" {
                expected.files.push_str("stream_max_retries = 0\n");
            }
            assert_eq!(templates, expected);
            let profile = s.profile(&directory()).unwrap();
            profile.apply(&mut templates, s.catalog().unwrap().query().unwrap());
            let cmd = templates
                .render(&TemplateContext {
                    model: s.model.into(),
                    home: "/isolated".into(),
                    prompt: "hello".into(),
                    base_url: s.base.into(),
                    api_key: "secret-key".into(),
                    ..Default::default()
                })
                .unwrap();
            for args in [&cmd.argv, cmd.continue_argv.as_ref().unwrap()] {
                assert!(!args
                    .iter()
                    .any(|s| s.contains("web_search") || s.contains("secret-key")));
                if app == "codex" {
                    assert!(args.iter().any(|arg| arg == "read-only"));
                    assert!(args.iter().any(|arg| arg == "approval_policy=never"));
                } else {
                    assert!(args.windows(2).any(|a| a == ["--effort", "high"]));
                    assert!(args.windows(2).any(|a| a == ["--allowedTools", "Read"]));
                }
            }
            if app == "codex" {
                let toml = &cmd.files[0].content;
                assert_eq!(toml.matches("stream_max_retries").count(), 1);
                assert!(
                    toml.find("stream_max_retries = 0").unwrap()
                        > toml.find("[model_providers.tokenswitch]").unwrap()
                );
                assert!(toml.contains("model_catalog_url = \"https://share.router.test/v1/models?app=codex&expectedShareId=share-id&expectedProviderId=app-provider\""));
                assert!(
                    toml.find("web_search = \"disabled\"").unwrap()
                        < toml.find("[model_providers.tokenswitch]").unwrap()
                );
                assert!(!toml.contains("secret-key"));
            } else {
                for (key, val) in [
                    ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "32000"),
                    ("ENABLE_TOOL_SEARCH", "false"),
                    ("CLAUDE_CODE_DISABLE_THINKING", "1"),
                ] {
                    assert!(cmd.env.contains(&(key.into(), val.into())));
                }
            }
            agent.continue_template.push_str("--edited");
            assert!(seed::zen_preset_app(&agent).is_none());
            assert_eq!(
                command_templates_from_agent(&agent, true),
                command_templates_from_agent(&agent, false)
            );
        }
        assert_eq!(count, 2);
    }
}
