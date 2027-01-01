use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Redirect, Response};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::oauth::{Identity, ProviderKind};
use crate::tokens::{TokenIssuer, TokenPair};
use crate::{state, steam};

/// A completed login's tokens, held just long enough for the one
/// server-to-server call that trades `code` for them (see `exchange`) --
/// single-use (removed from the map on either a successful exchange or
/// expiry), so this is deliberately not a general-purpose session store.
pub struct ExchangeEntry {
    tokens: TokenPair,
    expires_at: std::time::Instant,
}

const EXCHANGE_CODE_TTL: std::time::Duration = std::time::Duration::from_secs(120);

pub struct AppState {
    pub pool: sqlx::PgPool,
    pub signer: crate::signing::Signer,
    pub http: reqwest::Client,
    pub base_url: String,
    /// See `config::Config::allowed_redirect_origins`.
    pub allowed_redirect_origins: Vec<String>,
    pub issuer: String,
    pub audience: String,
    pub oauth_providers: HashMap<ProviderKind, crate::oauth::OAuthProvider>,
    /// `None` if none are configured.
    pub service_accounts: Option<crate::service_account::ServiceAccounts>,
    pub exchange_codes: Mutex<HashMap<String, ExchangeEntry>>,
}

impl AppState {
    fn token_issuer(&self) -> TokenIssuer<'_> {
        TokenIssuer {
            signer: &self.signer,
            issuer: self.issuer.clone(),
            audience: self.audience.clone(),
        }
    }

    /// Verifies a bearer access token this service itself issued -- used
    /// only to authorize the "link a second provider to my account" case,
    /// so this never needs to call out to its own JWKS endpoint over HTTP.
    fn verify_bearer(&self, headers: &HeaderMap) -> Option<Uuid> {
        let token = headers
            .get(axum::http::header::AUTHORIZATION)?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")?;
        let key = jsonwebtoken::DecodingKey::from_jwk(&self.signer.jwk).ok()?;
        let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::ES256);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.audience]);
        #[derive(Deserialize)]
        struct Claims {
            sub: String,
        }
        let data = jsonwebtoken::decode::<Claims>(token, &key, &validation).ok()?;
        Uuid::parse_str(&data.claims.sub).ok()
    }
}

pub async fn healthz() -> &'static str {
    "ok"
}

/// `GET /auth/providers` -- which login providers this deployment can
/// actually complete a login with.
///
/// A provider is only enabled when both its client id and secret are
/// present (see Config::from_env), so the set is deployment-specific and
/// a client has no way to know it otherwise: asking for an unconfigured
/// one 404s with "provider not configured". Without this, a UI has to
/// hardcode the full list and offer buttons that are guaranteed to fail.
///
/// Steam is always present -- it's OpenID 2.0 and needs no app
/// registration or credentials at all, so it works on a cluster where
/// nothing else is set up.
///
/// Unauthenticated on purpose: it is consumed by a login screen, so
/// requiring a token would be circular, and it discloses nothing beyond
/// which public login buttons to draw.
pub async fn providers(State(app): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let mut names = vec!["steam".to_string()];
    // Sorted so the button order is stable across restarts rather than
    // following HashMap iteration order.
    let mut configured: Vec<&'static str> = app
        .oauth_providers
        .keys()
        .map(|kind| kind.as_str())
        .collect();
    configured.sort_unstable();
    names.extend(configured.into_iter().map(str::to_string));
    // Only providers whose key says nothing to a person, i.e. "oidc".
    let labels: HashMap<&str, &str> = app
        .oauth_providers
        .iter()
        .filter_map(|(kind, provider)| Some((kind.as_str(), provider.label()?)))
        .collect();
    Json(serde_json::json!({ "providers": names, "labels": labels }))
}

/// `GET /auth/me` -- the caller's own identity and linked provider
/// accounts.
///
/// Exists so a signed-in UI can show who it is signed in as, and which
/// providers are already linked, without needing `admin:acl` (the only
/// other way to see linked accounts is AdminService.ListAcl, which
/// reports them for *everyone* and is deliberately privileged).
/// Authenticated by the same bearer token everything else uses, and only
/// ever reports the token's own subject.
pub async fn me(State(app): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(user_id) = app.verify_bearer(&headers) else {
        return (StatusCode::UNAUTHORIZED, "missing or invalid bearer token").into_response();
    };

    match registry_db::linked_accounts_for_user(&app.pool, user_id).await {
        Ok(accounts) => Json(serde_json::json!({
            "subject": user_id.to_string(),
            "accounts": accounts
                .into_iter()
                .map(|(provider, provider_user_id, display_name)| serde_json::json!({
                    "provider": provider,
                    "provider_user_id": provider_user_id,
                    "display_name": display_name,
                }))
                .collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => {
            tracing::error!("failed to read linked accounts for {user_id}: {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to read linked accounts",
            )
                .into_response()
        }
    }
}

pub async fn jwks(State(app): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(app.signer.jwks_json())
}

/// `GET /auth/:provider/start` -- returns `{"url": "..."}` to redirect the
/// end user to, rather than a 302 itself, so a caller that already holds
/// this user's access token (e.g. a bot linking a second provider on the
/// user's behalf) can pass it via a normal `Authorization` header on this
/// request instead of it ever having to appear inside a browser-visible
/// URL. Direct human navigation (plain login, no header) works the same
/// way, just always in login mode.
pub async fn start(
    Path(provider): Path<String>,
    State(app): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let link_user_id = app.verify_bearer(&headers);
    let redirect_uri = query.get("redirect_uri").cloned();

    let state_token = match state::issue(
        &app.signer,
        &provider,
        link_user_id,
        redirect_uri,
        &app.allowed_redirect_origins,
    ) {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
    };

    if provider == "steam" {
        let return_to = format!(
            "{}/auth/steam/callback?state={}",
            app.base_url,
            urlencode(&state_token)
        );
        let url = steam::login_url(&return_to, &app.base_url);
        return Json(json!({ "url": url.to_string() })).into_response();
    }

    let Some(kind) = ProviderKind::parse(&provider) else {
        return (
            StatusCode::NOT_FOUND,
            format!("unknown provider: {provider}"),
        )
            .into_response();
    };
    let Some(oauth) = app.oauth_providers.get(&kind) else {
        return (
            StatusCode::NOT_FOUND,
            format!("provider not configured: {provider}"),
        )
            .into_response();
    };
    match oauth.authorize_url(&app.http, state_token).await {
        Ok(url) => Json(json!({ "url": url.to_string() })).into_response(),
        Err(e) => {
            tracing::error!("could not start a {provider} login: {e:#}");
            (
                StatusCode::BAD_GATEWAY,
                format!("{provider} login is not available right now"),
            )
                .into_response()
        }
    }
}

/// `GET /auth/:provider/callback` -- lands here directly from the
/// provider's own redirect. Two shapes, both driven by whether `start`
/// was called with a `redirect_uri` (see its own doc):
/// - No `redirect_uri` (a program calling this itself, e.g. a website's
///   own backend fetching the callback server-to-server): returns the
///   token pair as JSON directly, same as always.
/// - `redirect_uri` set (a real human in a browser -- the CLI's login
///   flow): 302s the browser to `redirect_uri?code=<one-time code>`
///   instead. The real tokens never appear in a URL (browser history,
///   referrer headers) -- `code` is only ever useful for one immediate
///   `POST /auth/exchange` call, which is expected to happen
///   server-to-server from whatever's listening at `redirect_uri`.
pub async fn callback(
    Path(provider): Path<String>,
    State(app): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(state_token) = query.get("state") else {
        return (StatusCode::BAD_REQUEST, "missing state").into_response();
    };
    let claims = match state::verify(&app.signer, state_token, &provider) {
        Ok(c) => c,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };

    let identity = if provider == "steam" {
        match steam::verify(&app.http, &query).await {
            Ok(steam_id) => Identity {
                provider_user_id: steam_id.clone(),
                display_name: steam_id,
                known_as: Vec::new(),
            },
            Err(e) => return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        }
    } else {
        let Some(kind) = ProviderKind::parse(&provider) else {
            return (
                StatusCode::NOT_FOUND,
                format!("unknown provider: {provider}"),
            )
                .into_response();
        };
        let Some(oauth) = app.oauth_providers.get(&kind) else {
            return (
                StatusCode::NOT_FOUND,
                format!("provider not configured: {provider}"),
            )
                .into_response();
        };
        let Some(code) = query.get("code").cloned() else {
            return (StatusCode::BAD_REQUEST, "missing code").into_response();
        };
        let access_token = match oauth.exchange_code(&app.http, code).await {
            Ok(t) => t,
            Err(e) => return (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
        };
        match oauth.fetch_identity(&app.http, &access_token).await {
            Ok(identity) => identity,
            Err(e) => return (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
        }
    };

    let Identity {
        provider_user_id,
        display_name,
        known_as,
    } = identity;

    let user_id_result = match claims.link_user_id {
        Some(existing_user_id) => registry_db::link_account_to_user(
            &app.pool,
            &provider,
            &provider_user_id,
            existing_user_id,
            &display_name,
        )
        .await
        .map(|()| existing_user_id),
        None => {
            match registry_db::find_linked_account(&app.pool, &provider, &provider_user_id).await {
                Ok(Some(user_id)) => Ok(user_id),
                Ok(None) => {
                    first_login(
                        &app.pool,
                        &provider,
                        &provider_user_id,
                        &display_name,
                        &known_as,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
    };
    let user_id = match user_id_result {
        Ok(id) => id,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    };

    let pair = match app.token_issuer().issue(&app.pool, user_id).await {
        Ok(pair) => pair,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
    };

    let Some(redirect_uri) = claims.redirect_uri else {
        return Json(pair).into_response();
    };
    let code = {
        use ring::rand::SecureRandom;
        let mut bytes = [0u8; 24];
        ring::rand::SystemRandom::new()
            .fill(&mut bytes)
            .expect("OS RNG must be available");
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
    };
    app.exchange_codes.lock().unwrap().insert(
        code.clone(),
        ExchangeEntry {
            tokens: pair,
            expires_at: std::time::Instant::now() + EXCHANGE_CODE_TTL,
        },
    );

    let separator = if redirect_uri.contains('?') { '&' } else { '?' };
    Redirect::to(&format!(
        "{redirect_uri}{separator}code={}",
        urlencode(&code)
    ))
    .into_response()
}

/// The account for a provider identity never seen before: the one its
/// `known_as` accounts already belong to, or else a new one.
async fn first_login(
    pool: &sqlx::PgPool,
    provider: &str,
    provider_user_id: &str,
    display_name: &str,
    known_as: &[(String, String)],
) -> sqlx::Result<Uuid> {
    let mut existing = Vec::new();
    for (known_provider, known_id) in known_as {
        if let Some(user_id) =
            registry_db::find_linked_account(pool, known_provider, known_id).await?
            && !existing.contains(&user_id)
        {
            existing.push(user_id);
        }
    }
    match existing[..] {
        [user_id] => {
            registry_db::link_account_to_user(
                pool,
                provider,
                provider_user_id,
                user_id,
                display_name,
            )
            .await?;
            tracing::info!("linked a new {provider} login to existing user {user_id}");
            Ok(user_id)
        }
        // Several different accounts: merging them is the person's call,
        // made by linking from the account page, not ours to guess.
        _ => {
            registry_db::create_user_and_link(pool, provider, provider_user_id, display_name).await
        }
    }
}

#[derive(Deserialize)]
pub struct RefreshRequest {
    refresh_token: String,
}

pub async fn refresh(
    State(app): State<Arc<AppState>>,
    Json(body): Json<RefreshRequest>,
) -> Response {
    match app
        .token_issuer()
        .refresh(&app.pool, &body.refresh_token)
        .await
    {
        Ok(pair) => Json(pair).into_response(),
        Err(_) => (
            StatusCode::UNAUTHORIZED,
            "invalid, expired, or already-used refresh token",
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct ExchangeRequest {
    code: String,
}

/// `POST /auth/exchange` -- trades a one-time code from a browser-redirect
/// callback (see `callback`'s own doc) for the real tokens. Whoever holds
/// `code` for the few seconds between the redirect landing and this call
/// is trusted implicitly (same threat model as an OAuth authorization
/// code) -- this is why `callback` only ever redirects to a loopback
/// address (validated at `state::issue` time): a code briefly visible in
/// a local process's own request log is a different risk than one
/// visible to any network intermediary.
pub async fn exchange(
    State(app): State<Arc<AppState>>,
    Json(body): Json<ExchangeRequest>,
) -> Response {
    let entry = app.exchange_codes.lock().unwrap().remove(&body.code);
    match entry {
        Some(entry) if entry.expires_at >= std::time::Instant::now() => {
            Json(entry.tokens).into_response()
        }
        _ => (
            StatusCode::UNAUTHORIZED,
            "invalid, expired, or already-used exchange code",
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct ServiceAccountRequest {
    token: String,
}

/// `POST /auth/service-account` -- trades a Kubernetes ServiceAccount token
/// for an access token. There is no refresh token: the caller's pod always
/// has a current ServiceAccount token to come back with.
pub async fn service_account(
    State(app): State<Arc<AppState>>,
    Json(body): Json<ServiceAccountRequest>,
) -> Response {
    let Some(accounts) = &app.service_accounts else {
        return (StatusCode::NOT_FOUND, "no service accounts are configured").into_response();
    };
    let subject = match accounts.verify(&body.token).await {
        Ok(Some(subject)) => subject,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                "invalid or unknown service account",
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!("cannot check a service account token: {e:#}");
            return (StatusCode::BAD_GATEWAY, "cannot check the token right now").into_response();
        }
    };
    match app.token_issuer().access_token(subject) {
        Ok(token) => Json(token).into_response(),
        Err(e) => {
            tracing::error!("cannot issue a token: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "cannot issue a token").into_response()
        }
    }
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}
