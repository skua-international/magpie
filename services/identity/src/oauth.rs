//! Generic OAuth2 login for Discord/GitHub/Google -- all three are plain
//! Authorization Code flow (no PKCE: this is a confidential server-side
//! client holding a client_secret, so PKCE's threat model doesn't apply)
//! followed by a plain authenticated GET against each provider's own "who
//! am I" REST endpoint. Deliberately not using each provider's OIDC
//! surface (Google has one, Discord/GitHub don't) -- treating all three
//! uniformly as OAuth2 + REST userinfo is simpler and avoids a third code
//! path for id_token verification that would only apply to one provider.
//!
//! `Oidc` is the odd one out only in where its URLs come from: an operator's
//! own OpenID Connect server (authentik, Keycloak, ...), read from its
//! discovery document. After that it is the same flow, userinfo included.

use oauth2::basic::BasicClient;
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet, EndpointSet,
    RedirectUrl, Scope, TokenResponse, TokenUrl,
};

type ConfiguredClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    Discord,
    Github,
    Google,
    Oidc,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::Github => "github",
            Self::Google => "google",
            Self::Oidc => "oidc",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "discord" => Some(Self::Discord),
            "github" => Some(Self::Github),
            "google" => Some(Self::Google),
            "oidc" => Some(Self::Oidc),
            _ => None,
        }
    }

    /// None for `Oidc`, whose endpoints are the operator's own.
    fn endpoints(self) -> Option<Endpoints> {
        let (auth, token, userinfo) = match self {
            Self::Discord => (
                "https://discord.com/api/oauth2/authorize",
                "https://discord.com/api/oauth2/token",
                "https://discord.com/api/users/@me",
            ),
            Self::Github => (
                "https://github.com/login/oauth/authorize",
                "https://github.com/login/oauth/access_token",
                "https://api.github.com/user",
            ),
            Self::Google => (
                "https://accounts.google.com/o/oauth2/v2/auth",
                "https://oauth2.googleapis.com/token",
                "https://www.googleapis.com/oauth2/v3/userinfo",
            ),
            Self::Oidc => return None,
        };
        Some(Endpoints {
            issuer: String::new(),
            authorization_endpoint: auth.to_string(),
            token_endpoint: token.to_string(),
            userinfo_endpoint: userinfo.to_string(),
        })
    }

    fn scopes(self) -> &'static [&'static str] {
        match self {
            Self::Discord => &["identify"],
            Self::Github => &["read:user"],
            Self::Google | Self::Oidc => &["openid", "profile"],
        }
    }
}

/// The part of an OpenID Connect discovery document this needs.
#[derive(Clone, Debug, serde::Deserialize)]
struct Endpoints {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    userinfo_endpoint: String,
}

/// Who a provider says someone is.
#[derive(Debug, PartialEq, Eq)]
pub struct Identity {
    pub provider_user_id: String,
    pub display_name: String,
    /// `(provider, provider_user_id)` pairs an OIDC server vouches for as
    /// the same person -- see `config::OidcConfig::link_claim`.
    pub known_as: Vec<(String, String)>,
}

pub struct OAuthProvider {
    kind: ProviderKind,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    oidc: Option<crate::config::OidcConfig>,
    /// Filled on first use rather than at startup, so an unreachable OIDC
    /// server only breaks its own login and not every other one.
    endpoints: tokio::sync::OnceCell<Endpoints>,
}

impl OAuthProvider {
    pub fn new(config: &crate::config::ProviderConfig, redirect_uri: String) -> Self {
        Self {
            kind: config.kind,
            client_id: config.client_id.clone(),
            client_secret: config.client_secret.clone(),
            redirect_uri,
            oidc: config.oidc.clone(),
            endpoints: tokio::sync::OnceCell::new_with(config.kind.endpoints()),
        }
    }

    /// What a login button should say, if not the provider's own name.
    pub fn label(&self) -> Option<&str> {
        self.oidc.as_ref().map(|oidc| oidc.name.as_str())
    }

    async fn endpoints(&self, http: &reqwest::Client) -> anyhow::Result<&Endpoints> {
        self.endpoints
            .get_or_try_init(|| async {
                let issuer = &self
                    .oidc
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no issuer configured"))?
                    .issuer;
                let url = format!(
                    "{}/.well-known/openid-configuration",
                    issuer.trim_end_matches('/')
                );
                let found: Endpoints = http
                    .get(&url)
                    .timeout(std::time::Duration::from_secs(10))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                // Required by OpenID Connect Discovery 4.3. A slash more or
                // less is the usual typo and points at the same server.
                if found.issuer.trim_end_matches('/') != issuer.trim_end_matches('/') {
                    anyhow::bail!("{url} belongs to issuer {}, not {issuer}", found.issuer);
                }
                Ok(found)
            })
            .await
    }

    async fn client(&self, http: &reqwest::Client) -> anyhow::Result<ConfiguredClient> {
        let endpoints = self.endpoints(http).await?;
        Ok(BasicClient::new(ClientId::new(self.client_id.clone()))
            .set_client_secret(ClientSecret::new(self.client_secret.clone()))
            .set_auth_uri(AuthUrl::new(endpoints.authorization_endpoint.clone())?)
            .set_token_uri(TokenUrl::new(endpoints.token_endpoint.clone())?)
            .set_redirect_uri(RedirectUrl::new(self.redirect_uri.clone())?))
    }

    /// `state` should be one of our own signed `state::StateClaims` tokens
    /// -- see that module's doc comment for why we don't use oauth2's
    /// built-in random-CSRF-token-plus-session-storage pattern.
    pub async fn authorize_url(
        &self,
        http: &reqwest::Client,
        state: String,
    ) -> anyhow::Result<url::Url> {
        let client = self.client(http).await?;
        let mut req = client.authorize_url(move || CsrfToken::new(state));
        for scope in self.kind.scopes() {
            req = req.add_scope(Scope::new((*scope).to_string()));
        }
        let (url, _csrf) = req.url();
        Ok(url)
    }

    pub async fn exchange_code(
        &self,
        http: &reqwest::Client,
        code: String,
    ) -> anyhow::Result<String> {
        let token = self
            .client(http)
            .await?
            .exchange_code(AuthorizationCode::new(code))
            .request_async(http)
            .await
            .map_err(|e| anyhow::anyhow!("token exchange failed: {e}"))?;
        Ok(token.access_token().secret().clone())
    }

    pub async fn fetch_identity(
        &self,
        http: &reqwest::Client,
        access_token: &str,
    ) -> anyhow::Result<Identity> {
        let userinfo = &self.endpoints(http).await?.userinfo_endpoint;
        let mut req = http.get(userinfo).bearer_auth(access_token);
        if matches!(self.kind, ProviderKind::Github) {
            // GitHub's API rejects requests with no User-Agent.
            req = req.header("User-Agent", "magpie-identity");
        }
        let body = req.send().await?.error_for_status()?.json().await?;
        let link_claim = self.oidc.as_ref().and_then(|o| o.link_claim.as_deref());
        parse_identity(self.kind, &body, link_claim)
    }
}

fn parse_identity(
    kind: ProviderKind,
    body: &serde_json::Value,
    link_claim: Option<&str>,
) -> anyhow::Result<Identity> {
    let text = |key: &str| body[key].as_str().filter(|s| !s.is_empty());
    let (id, name) = match kind {
        ProviderKind::Discord => (text("id").map(str::to_string), text("username")),
        ProviderKind::Github => (body["id"].as_i64().map(|id| id.to_string()), text("login")),
        ProviderKind::Google => (text("sub").map(str::to_string), text("name")),
        ProviderKind::Oidc => (
            text("sub").map(str::to_string),
            text("preferred_username").or(text("name")),
        ),
    };
    let known_as = link_claim
        .and_then(|claim| body[claim].as_object())
        .into_iter()
        .flatten()
        .filter_map(|(provider, id)| Some((provider.clone(), id.as_str()?.to_string())))
        .filter(|(_, id)| !id.is_empty())
        .collect();
    Ok(Identity {
        provider_user_id: id
            .ok_or_else(|| anyhow::anyhow!("{} userinfo missing user id", kind.as_str()))?,
        display_name: name.unwrap_or_default().to_string(),
        known_as,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn oidc_identity_with_links() {
        let body = json!({
            "sub": "abc", "preferred_username": "someone", "name": "Some One",
            "accounts": {"discord": "42", "steam": "", "github": 7},
        });
        let got = parse_identity(ProviderKind::Oidc, &body, Some("accounts")).unwrap();
        assert_eq!(got.provider_user_id, "abc");
        assert_eq!(got.display_name, "someone");
        // Empty and non-string IDs are dropped, never matched.
        assert_eq!(
            got.known_as,
            vec![("discord".to_string(), "42".to_string())]
        );
    }

    #[test]
    fn links_are_ignored_unless_configured() {
        let body = json!({"sub": "abc", "accounts": {"discord": "42"}});
        let got = parse_identity(ProviderKind::Oidc, &body, None).unwrap();
        assert!(got.known_as.is_empty());
    }

    #[test]
    fn missing_id_is_an_error() {
        for kind in [
            ProviderKind::Discord,
            ProviderKind::Github,
            ProviderKind::Google,
            ProviderKind::Oidc,
        ] {
            assert!(parse_identity(kind, &json!({"sub": "", "name": "x"}), None).is_err());
        }
    }

    #[test]
    fn github_id_is_a_number() {
        let body = json!({"id": 7, "login": "octocat"});
        let got = parse_identity(ProviderKind::Github, &body, None).unwrap();
        assert_eq!(got.provider_user_id, "7");
    }
}
