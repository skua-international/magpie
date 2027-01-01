//! Sign-in for programs running in the same cluster, such as a chat bot.
//!
//! A program proves who it is with the token Kubernetes already mounts into
//! its pod, so there is no password to create, store or renew. Kubernetes
//! checks that token (TokenReview), and only accounts an operator listed in
//! the chart's `identity.serviceAccounts` get in, with the scopes listed
//! there.

use std::collections::HashMap;

use anyhow::{Context, bail};
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec, TokenReviewStatus};
use kube::api::{Api, PostParams};
use serde::Deserialize;

/// How Kubernetes names a ServiceAccount, and the `sub` of the tokens
/// issued here. A person's `sub` is a UUID, so the two cannot collide.
const PREFIX: &str = "system:serviceaccount:";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    namespace: String,
    name: String,
    scopes: Vec<String>,
}

/// Allowed accounts, as subject -> scopes.
pub type Accounts = HashMap<String, Vec<String>>;

/// Parses the JSON list the chart passes on. Refuses to start on a mistake:
/// a misspelled scope would otherwise only show up as a confusing 403.
pub fn parse(json: &str) -> anyhow::Result<Accounts> {
    let entries: Vec<Entry> =
        serde_json::from_str(json).context("SERVICE_ACCOUNTS is not a valid list")?;
    let mut out = Accounts::new();
    for e in entries {
        if e.namespace.is_empty() || e.name.is_empty() || e.scopes.is_empty() {
            bail!("a service account needs a namespace, a name and scopes");
        }
        // Not "*" either: a program gets the scopes it needs, by name.
        if let Some(bad) = e
            .scopes
            .iter()
            .find(|s| !authn::authz::KNOWN_SCOPES.contains(&s.as_str()))
        {
            bail!("{}/{}: unknown scope {bad:?}", e.namespace, e.name);
        }
        let subject = format!("{PREFIX}{}:{}", e.namespace, e.name);
        if out.insert(subject, e.scopes).is_some() {
            bail!("{}/{} is listed twice", e.namespace, e.name);
        }
    }
    Ok(out)
}

/// Makes the stored grants match the configuration, including for accounts
/// that are no longer in it.
pub async fn sync_grants(pool: &sqlx::PgPool, accounts: &Accounts) -> anyhow::Result<()> {
    for subject in registry_db::subjects_with_prefix(pool, PREFIX).await? {
        if !accounts.contains_key(&subject) {
            registry_db::set_scopes(pool, &subject, &[]).await?;
        }
    }
    for (subject, scopes) in accounts {
        registry_db::set_scopes(pool, subject, scopes).await?;
    }
    Ok(())
}

pub struct ServiceAccounts {
    client: kube::Client,
    accounts: Accounts,
    audience: String,
}

impl ServiceAccounts {
    pub fn new(client: kube::Client, accounts: Accounts, audience: String) -> Self {
        Self {
            client,
            accounts,
            audience,
        }
    }

    /// The subject `token` belongs to; `None` if it is not valid or not
    /// allowed in. An error means Kubernetes could not be asked.
    pub async fn verify(&self, token: &str) -> anyhow::Result<Option<String>> {
        let review = TokenReview {
            spec: TokenReviewSpec {
                token: token.to_string(),
                // Without this, Kubernetes would accept a token meant for
                // its own API, which every pod has by default.
                audiences: Some(vec![self.audience.clone()]),
            },
            ..Default::default()
        };
        let answer = Api::<TokenReview>::all(self.client.clone())
            .create(&PostParams::default(), &review)
            .await
            .context("TokenReview failed")?;
        Ok(answer
            .status
            .and_then(|s| allowed(&s, &self.audience, &self.accounts)))
    }
}

fn allowed(status: &TokenReviewStatus, audience: &str, accounts: &Accounts) -> Option<String> {
    let for_us = status
        .audiences
        .as_ref()
        .is_some_and(|a| a.iter().any(|a| a == audience));
    if status.authenticated != Some(true) || !for_us {
        return None;
    }
    let username = status.user.as_ref()?.username.as_ref()?;
    accounts.contains_key(username).then(|| username.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::authentication::v1::UserInfo;

    const BOT: &str = r#"[{"namespace":"bots","name":"bot","scopes":["missions:write"]}]"#;

    fn status(authenticated: bool, audience: &str, username: &str) -> TokenReviewStatus {
        TokenReviewStatus {
            authenticated: Some(authenticated),
            audiences: Some(vec![audience.to_string()]),
            user: Some(UserInfo {
                username: Some(username.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn only_listed_accounts_with_a_token_for_us_get_in() {
        let accounts = parse(BOT).unwrap();
        let bot = "system:serviceaccount:bots:bot";
        let check = |s: TokenReviewStatus| allowed(&s, "magpie", &accounts);

        assert_eq!(check(status(true, "magpie", bot)).as_deref(), Some(bot));
        assert_eq!(check(status(false, "magpie", bot)), None);
        assert_eq!(check(status(true, "https://kubernetes", bot)), None);
        assert_eq!(
            check(status(true, "magpie", "system:serviceaccount:bots:other")),
            None
        );
        assert_eq!(check(TokenReviewStatus::default()), None);
        // An API server too old to know about audiences leaves them out.
        let mut without = status(true, "magpie", bot);
        without.audiences = None;
        assert_eq!(check(without), None);
    }

    #[test]
    fn mistakes_in_the_configuration_are_refused() {
        assert!(parse("[]").unwrap().is_empty());
        for bad in [
            "nonsense",
            r#"[{"namespace":"a","name":"b","scopes":["*"]}]"#,
            r#"[{"namespace":"a","name":"b","scopes":["mission:write"]}]"#,
            r#"[{"namespace":"a","name":"b","scopes":[]}]"#,
            r#"[{"namespace":"","name":"b","scopes":["missions:read"]}]"#,
            r#"[{"namespace":"a","name":"b","scope":["missions:read"]}]"#,
            r#"[{"namespace":"a","name":"b","scopes":["missions:read"]},{"namespace":"a","name":"b","scopes":["missions:write"]}]"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
