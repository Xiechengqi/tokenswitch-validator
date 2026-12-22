//! Request a bounded delegation only from the configured Router, never the Share host.
use anyhow::{ensure, Result};
use reqwest::{Client, Url};
use serde_json::json;

pub(crate) struct Lease {
    client: Client,
    url: Url,
    pub token: String,
}
impl Lease {
    pub(crate) async fn issue(
        router: &str,
        share: &str,
        key: &str,
        protocol: &str,
        model: &str,
    ) -> Result<Self> {
        let mut url = Url::parse(router)?;
        ensure!(
            url.scheme() == "https" || url.host_str() == Some("127.0.0.1"),
            "router tls"
        );
        ensure!(
            url.username().is_empty() && url.password().is_none() && url.query().is_none(),
            "invalid router"
        );
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("router origin"))?
            .pop_if_empty()
            .extend(["v1", "shares", share, "diagnostic-leases"]);
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(5))
            .build()?;
        #[derive(serde::Deserialize)]
        struct Reply {
            token: String,
        }
        let reply = client
            .post(url.clone())
            .bearer_auth(key)
            .json(&json!({"protocol":protocol,"model":model,"requests":8}))
            .send()
            .await?
            .error_for_status()?
            .json::<Reply>()
            .await?;
        ensure!(
            reply.token.starts_with("tsdiag_") && reply.token.len() == 71,
            "invalid lease"
        );
        Ok(Self {
            client,
            url,
            token: reply.token,
        })
    }
    pub(crate) async fn revoke(self) {
        if !matches!(self.client.delete(self.url).bearer_auth(self.token).send().await,Ok(r) if r.status().is_success())
        {
            tracing::warn!("diagnostic lease revocation not confirmed; bounded by router expiry");
        }
    }
}
