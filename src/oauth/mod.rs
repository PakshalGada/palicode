//! OAuth 2.0 login for model providers.
//!
//! Two flows are supported:
//! - RFC 8628 device authorization (`--device`), for SSH/containers.
//! - Authorization code + PKCE with a loopback callback (default browser flow).
//!
//! Tokens are persisted by [`crate::credentials`] with user-only permissions,
//! and [`ensure_fresh`] refreshes them before a provider is built.

use crate::credentials::{self, OAuthCredential};
use anyhow::{Context, Result, bail};
use axum::{
    Router,
    extract::{Query, State},
    response::Html,
    routing::get,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tracing::{debug, warn};

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const DEFAULT_DEVICE_INTERVAL_SECS: u64 = 5;
const DEVICE_SLOW_DOWN_SECS: u64 = 5;
const DEVICE_MAX_WAIT_SECS: u64 = 30 * 60;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const REFRESH_SKEW_SECS: i64 = 60;

#[derive(Debug, Clone)]
pub struct OAuthEndpoints {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub authorize_url: Option<String>,
    pub device_authorization_url: Option<String>,
    pub token_url: String,
    pub scopes: Vec<String>,
    /// Optional extra query parameters for the authorization endpoint.
    pub extra_authorize_params: Vec<(String, String)>,
    /// Optional fixed redirect URI. When set, `callback_port` should also be
    /// set so the loopback listener uses the port the provider registered.
    pub redirect_uri: Option<String>,
    pub callback_port: Option<u16>,
}

impl OAuthEndpoints {
    pub fn scope_string(&self) -> String {
        self.scopes.join(" ")
    }
}

#[derive(Debug, Clone)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
    pub token_type: Option<String>,
    pub scope: Option<String>,
}

impl OAuthTokens {
    pub fn into_credential(self, endpoints: &OAuthEndpoints) -> OAuthCredential {
        OAuthCredential {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            expires_at: self.expires_at,
            token_url: endpoints.token_url.clone(),
            client_id: endpoints.client_id.clone(),
            client_secret: endpoints.client_secret.clone(),
            scope: self.scope.or_else(|| {
                let scope = endpoints.scope_string();
                (!scope.is_empty()).then_some(scope)
            }),
        }
    }
}

/// RFC 8628 device flow. Prints the verification URL/code and polls until the
/// user completes authorization or the code expires.
pub async fn device_login(
    endpoints: &OAuthEndpoints,
    client: &reqwest::Client,
) -> Result<OAuthTokens> {
    let device_url = endpoints
        .device_authorization_url
        .as_deref()
        .context("this provider does not support device authorization")?;

    let mut form = BTreeMap::new();
    form.insert("client_id", endpoints.client_id.clone());
    let scope = endpoints.scope_string();
    if !scope.is_empty() {
        form.insert("scope", scope);
    }

    let (status, value) = post_form(client, device_url, &form, "device authorization").await?;
    if !status.is_success() {
        bail!(
            "device authorization failed: {}",
            oauth_error(&value).unwrap_or_else(|| format!("HTTP {status}"))
        );
    }

    let device_code = required_str(&value, "device_code")?;
    let user_code = required_str(&value, "user_code")?;
    let verification_uri = value
        .get("verification_uri")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let verification_uri_complete = value
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            (!verification_uri.is_empty())
                .then(|| format!("{verification_uri}?user_code={user_code}"))
        });
    let expires_in = number(&value, "expires_in")
        .unwrap_or(900)
        .clamp(1, DEVICE_MAX_WAIT_SECS as i64) as u64;
    let interval = number(&value, "interval")
        .unwrap_or(DEFAULT_DEVICE_INTERVAL_SECS as i64)
        .max(0) as u64;

    eprintln!("To sign in, open this URL in a browser:");
    if let Some(url) = &verification_uri_complete {
        eprintln!("  {url}");
    } else if !verification_uri.is_empty() {
        eprintln!("  {verification_uri}");
    }
    eprintln!("and enter the code: {user_code}");
    eprintln!("Waiting for authorization…");

    if let Some(url) = verification_uri_complete.as_deref() {
        open_browser(url);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(expires_in);
    let mut interval = interval;
    loop {
        if tokio::time::Instant::now() >= deadline {
            bail!("device code expired; run `palicode auth login <provider> --device` again");
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;

        let mut form = BTreeMap::new();
        form.insert("client_id", endpoints.client_id.clone());
        form.insert("device_code", device_code.clone());
        form.insert("grant_type", DEVICE_GRANT.to_string());
        if let Some(secret) = &endpoints.client_secret {
            form.insert("client_secret", secret.clone());
        }

        let (status, value) =
            post_form(client, &endpoints.token_url, &form, "device token").await?;
        if status.is_success()
            && let Some(token) = value.get("access_token").and_then(Value::as_str)
        {
            return parse_tokens(&value, Some(token.to_string()));
        }

        match value.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval = interval.saturating_add(DEVICE_SLOW_DOWN_SECS);
                continue;
            }
            Some(other) => bail!(
                "device authorization failed: {}",
                value
                    .get("error_description")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| other.to_string())
            ),
            None => bail!(
                "device token request failed: {}",
                oauth_error(&value).unwrap_or_else(|| format!("HTTP {status}"))
            ),
        }
    }
}

/// Authorization code + PKCE flow with a loopback callback listener.
pub async fn browser_login(
    endpoints: &OAuthEndpoints,
    client: &reqwest::Client,
) -> Result<OAuthTokens> {
    browser_login_with(endpoints, client, open_browser).await
}

async fn browser_login_with<F>(
    endpoints: &OAuthEndpoints,
    client: &reqwest::Client,
    open: F,
) -> Result<OAuthTokens>
where
    F: Fn(&str),
{
    let authorize_url = endpoints
        .authorize_url
        .as_deref()
        .context("this provider does not support browser authorization")?;

    let port = endpoints.callback_port.unwrap_or(0);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("cannot bind OAuth callback listener on port {port}"))?;
    let local = listener
        .local_addr()
        .context("cannot read callback address")?;
    let redirect_uri = endpoints
        .redirect_uri
        .clone()
        .unwrap_or_else(|| format!("http://127.0.0.1:{}/callback", local.port()));

    let (tx, mut rx) = mpsc::unbounded_channel();
    let state = CallbackState { tx };
    let app = Router::new()
        .route("/callback", get(callback))
        .with_state(state);
    let server = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            debug!(error = %err, "OAuth callback server stopped");
        }
    });

    let verifier = code_verifier();
    let challenge = code_challenge(&verifier);
    let oauth_state = uuid::Uuid::new_v4().simple().to_string();
    let mut url = reqwest::Url::parse(authorize_url)
        .with_context(|| format!("invalid authorize URL '{authorize_url}'"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", &endpoints.client_id);
        query.append_pair("redirect_uri", &redirect_uri);
        let scope = endpoints.scope_string();
        if !scope.is_empty() {
            query.append_pair("scope", &scope);
        }
        query.append_pair("state", &oauth_state);
        query.append_pair("code_challenge", &challenge);
        query.append_pair("code_challenge_method", "S256");
        for (key, value) in &endpoints.extra_authorize_params {
            query.append_pair(key, value);
        }
    }

    eprintln!("Opening the browser to sign in:");
    eprintln!("  {url}");
    open(url.as_str());

    let callback = tokio::time::timeout(CALLBACK_TIMEOUT, rx.recv()).await;
    server.abort();
    let callback = callback
        .context("timed out waiting for the OAuth browser callback")?
        .context("OAuth callback listener closed")?;

    if let Some(error) = callback.error {
        bail!(
            "authorization failed: {}{}",
            error,
            callback
                .error_description
                .map(|description| format!(" ({description})"))
                .unwrap_or_default()
        );
    }
    if callback.state.as_deref() != Some(oauth_state.as_str()) {
        bail!("OAuth state mismatch; start the login again");
    }
    let code = callback
        .code
        .context("OAuth callback did not include a code")?;
    exchange_code(endpoints, &code, &verifier, &redirect_uri, client).await
}

/// Exchange an authorization code for tokens. Public for tests and for callers
/// that already have a code from a custom callback UI.
pub async fn exchange_code(
    endpoints: &OAuthEndpoints,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    client: &reqwest::Client,
) -> Result<OAuthTokens> {
    let mut form = BTreeMap::new();
    form.insert("grant_type", "authorization_code".to_string());
    form.insert("code", code.to_string());
    form.insert("redirect_uri", redirect_uri.to_string());
    form.insert("client_id", endpoints.client_id.clone());
    form.insert("code_verifier", code_verifier.to_string());
    if let Some(secret) = &endpoints.client_secret {
        form.insert("client_secret", secret.clone());
    }

    let (status, value) = post_form(client, &endpoints.token_url, &form, "token exchange").await?;
    if !status.is_success() {
        bail!(
            "token exchange failed: {}",
            oauth_error(&value).unwrap_or_else(|| format!("HTTP {status}"))
        );
    }
    let token = value
        .get("access_token")
        .and_then(Value::as_str)
        .context("token exchange response did not include access_token")?;
    parse_tokens(&value, Some(token.to_string()))
}

/// Refresh an access token, preserving the old refresh token when the server
/// does not rotate it.
pub async fn refresh(
    endpoints: &OAuthEndpoints,
    refresh_token: &str,
    client: &reqwest::Client,
) -> Result<OAuthTokens> {
    let mut form = BTreeMap::new();
    form.insert("grant_type", "refresh_token".to_string());
    form.insert("refresh_token", refresh_token.to_string());
    form.insert("client_id", endpoints.client_id.clone());
    if let Some(secret) = &endpoints.client_secret {
        form.insert("client_secret", secret.clone());
    }
    let scope = endpoints.scope_string();
    if !scope.is_empty() {
        form.insert("scope", scope);
    }

    let (status, value) = post_form(client, &endpoints.token_url, &form, "token refresh").await?;
    if !status.is_success() {
        bail!(
            "token refresh failed: {}",
            oauth_error(&value).unwrap_or_else(|| format!("HTTP {status}"))
        );
    }
    let token = value
        .get("access_token")
        .and_then(Value::as_str)
        .context("token refresh response did not include access_token")?;
    let mut tokens = parse_tokens(&value, Some(token.to_string()))?;
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(refresh_token.to_string());
    }
    Ok(tokens)
}

/// Whether a stored provider token is expired (or about to expire).
///
/// Used by the non-blocking startup path: refreshing requires a network call,
/// so the caller falls back to the blocking resolver when this returns true.
pub fn needs_refresh(provider: &str) -> bool {
    let Some(stored) = credentials::oauth_for(provider) else {
        return false;
    };
    let now = now_epoch();
    match stored.expires_at {
        Some(expires_at) => expires_at <= now + REFRESH_SKEW_SECS,
        None => false,
    }
}

/// Refresh a stored provider token if it is expired or about to expire.
pub async fn ensure_fresh(provider: &str, client: &reqwest::Client) -> Result<()> {
    let Some(stored) = credentials::oauth_for(provider) else {
        return Ok(());
    };
    let now = now_epoch();
    let fresh = match stored.expires_at {
        Some(expires_at) => expires_at > now + REFRESH_SKEW_SECS,
        None => true,
    };
    if fresh {
        return Ok(());
    }
    let Some(refresh_token) = stored
        .refresh_token
        .as_deref()
        .filter(|token| !token.is_empty())
    else {
        bail!(
            "OAuth token for '{provider}' expired and has no refresh token; run `palicode auth login {provider}`"
        );
    };
    let endpoints = OAuthEndpoints {
        client_id: stored.client_id.clone(),
        client_secret: stored.client_secret.clone(),
        authorize_url: None,
        device_authorization_url: None,
        token_url: stored.token_url.clone(),
        scopes: stored
            .scope
            .as_deref()
            .map(|scope| scope.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default(),
        extra_authorize_params: Vec::new(),
        redirect_uri: None,
        callback_port: None,
    };
    match refresh(&endpoints, refresh_token, client).await {
        Ok(tokens) => {
            credentials::set_oauth(provider, tokens.into_credential(&endpoints))?;
            debug!(provider, "refreshed OAuth access token");
            Ok(())
        }
        Err(err) => {
            warn!(provider, error = %err, "OAuth refresh failed");
            bail!(
                "cannot refresh OAuth token for '{provider}': {err:#}\nrun `palicode auth login {provider}`"
            )
        }
    }
}

pub fn code_verifier() -> String {
    // 64 unreserved characters, within RFC 7636's 43–128 range.
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

pub fn code_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn parse_tokens(value: &Value, access_token: Option<String>) -> Result<OAuthTokens> {
    let access_token = access_token
        .or_else(|| {
            value
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .context("OAuth response did not include access_token")?;
    let expires_in = number(value, "expires_in");
    Ok(OAuthTokens {
        access_token,
        refresh_token: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string),
        expires_at: expires_in.map(|seconds| now_epoch() + seconds),
        token_type: value
            .get("token_type")
            .and_then(Value::as_str)
            .map(str::to_string),
        scope: value
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

async fn post_form(
    client: &reqwest::Client,
    url: &str,
    form: &BTreeMap<&str, String>,
    label: &str,
) -> Result<(reqwest::StatusCode, Value)> {
    let response = client
        .post(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(form)
        .send()
        .await
        .with_context(|| format!("{label} request to '{url}' failed"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or_else(|_| {
        json!({
            "error": "invalid_response",
            "error_description": text.chars().take(1_000).collect::<String>(),
        })
    });
    Ok((status, value))
}

fn oauth_error(value: &Value) -> Option<String> {
    let code = value.get("error").and_then(Value::as_str)?;
    let description = value
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("");
    Some(if description.is_empty() {
        code.to_string()
    } else {
        format!("{code}: {description}")
    })
}

fn number(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

fn required_str(value: &Value, key: &str) -> Result<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("OAuth response did not include {key}"))
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let command = ("open", vec![url]);
    #[cfg(target_os = "windows")]
    let command = ("cmd", vec!["/C", "start", "", url]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let command = ("xdg-open", vec![url]);

    #[cfg(any(target_os = "macos", target_os = "windows", unix))]
    if let Err(err) = std::process::Command::new(command.0)
        .args(command.1)
        .spawn()
    {
        debug!(error = %err, "cannot open a browser; use the printed URL");
    }
}

#[derive(Clone)]
struct CallbackState {
    tx: mpsc::UnboundedSender<CallbackResult>,
}

#[derive(Debug)]
struct CallbackResult {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

async fn callback(
    State(state): State<CallbackState>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Html<&'static str> {
    let result = CallbackResult {
        code: params.get("code").cloned(),
        state: params.get("state").cloned(),
        error: params.get("error").cloned(),
        error_description: params.get("error_description").cloned(),
    };
    let ok = result.error.is_none();
    let _ = state.tx.send(result);
    if ok {
        Html(
            "<html><body><h1>Signed in to palicode</h1><p>You can close this tab.</p></body></html>",
        )
    } else {
        Html(
            "<html><body><h1>Sign-in failed</h1><p>Return to the terminal for details.</p></body></html>",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json,
        extract::Form,
        http::StatusCode,
        response::Redirect,
        routing::{get, post},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    async fn spawn(app: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
    }

    fn client() -> reqwest::Client {
        reqwest::Client::new()
    }

    #[test]
    fn pkce_challenge_is_s256() {
        let verifier = code_verifier();
        assert!((43..=128).contains(&verifier.len()));
        let challenge = code_challenge(&verifier);
        assert_eq!(challenge.len(), 43);
        assert_eq!(challenge, code_challenge(&verifier));
        let decoded = URL_SAFE_NO_PAD.decode(challenge).unwrap();
        assert_eq!(decoded.len(), 32);
    }

    #[tokio::test]
    async fn device_flow_polls_until_authorized() {
        let polls = Arc::new(AtomicUsize::new(0));
        let state = polls.clone();
        let app = Router::new()
            .route(
                "/device",
                post(|Form(form): Form<BTreeMap<String, String>>| async move {
                    assert_eq!(form["client_id"], "test-client");
                    Json(json!({
                        "device_code": "device-1",
                        "user_code": "ABCD-EFGH",
                        "verification_uri": "https://example.test/device",
                        "expires_in": "30",
                        "interval": "0"
                    }))
                }),
            )
            .route(
                "/token",
                post(move |Form(form): Form<BTreeMap<String, String>>| {
                    let state = state.clone();
                    async move {
                        assert_eq!(form["device_code"], "device-1");
                        let attempt = state.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"error": "authorization_pending"})),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": "access-1",
                                    "refresh_token": "refresh-1",
                                    "expires_in": 3600,
                                    "token_type": "Bearer",
                                    "scope": "openid offline_access"
                                })),
                            )
                        }
                    }
                }),
            );
        let base = spawn(app).await;
        let endpoints = OAuthEndpoints {
            client_id: "test-client".to_string(),
            client_secret: None,
            authorize_url: None,
            device_authorization_url: Some(format!("{base}/device")),
            token_url: format!("{base}/token"),
            scopes: vec!["openid".to_string(), "offline_access".to_string()],
            extra_authorize_params: Vec::new(),
            redirect_uri: None,
            callback_port: None,
        };
        let tokens = device_login(&endpoints, &client()).await.unwrap();
        assert_eq!(tokens.access_token, "access-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-1"));
        assert!(tokens.expires_at.is_some());
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn browser_flow_completes_loopback_callback_with_pkce() {
        let app = Router::new()
            .route(
                "/authorize",
                get(
                    |Query(params): Query<BTreeMap<String, String>>| async move {
                        assert_eq!(params["code_challenge_method"], "S256");
                        assert_eq!(params["response_type"], "code");
                        let mut redirect = reqwest::Url::parse(&params["redirect_uri"]).unwrap();
                        redirect
                            .query_pairs_mut()
                            .append_pair("code", "auth-code")
                            .append_pair("state", &params["state"]);
                        Redirect::temporary(redirect.as_str())
                    },
                ),
            )
            .route(
                "/token",
                post(|Form(form): Form<BTreeMap<String, String>>| async move {
                    assert_eq!(form["grant_type"], "authorization_code");
                    assert_eq!(form["code"], "auth-code");
                    assert!(form["code_verifier"].len() >= 43);
                    Json(json!({
                        "access_token": "access-browser",
                        "refresh_token": "refresh-browser",
                        "expires_in": 60
                    }))
                }),
            );
        let base = spawn(app).await;
        let endpoints = OAuthEndpoints {
            client_id: "test-client".to_string(),
            client_secret: None,
            authorize_url: Some(format!("{base}/authorize")),
            device_authorization_url: None,
            token_url: format!("{base}/token"),
            scopes: vec!["openid".to_string(), "offline_access".to_string()],
            extra_authorize_params: Vec::new(),
            redirect_uri: None,
            callback_port: None,
        };
        let http = client();
        let opener = http.clone();
        let handle = tokio::runtime::Handle::current();
        let tokens = tokio::time::timeout(
            Duration::from_secs(10),
            browser_login_with(&endpoints, &http, move |url| {
                let url = url.to_string();
                let client = opener.clone();
                handle.spawn(async move {
                    let _ = client.get(url).send().await;
                });
            }),
        )
        .await
        .expect("browser flow timed out")
        .unwrap();
        assert_eq!(tokens.access_token, "access-browser");
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-browser"));
    }

    #[tokio::test]
    async fn refresh_preserves_refresh_token_when_not_rotated() {
        let app = Router::new().route(
            "/token",
            post(|Form(form): Form<BTreeMap<String, String>>| async move {
                assert_eq!(form["grant_type"], "refresh_token");
                assert_eq!(form["refresh_token"], "refresh-1");
                Json(json!({
                    "access_token": "access-2",
                    "expires_in": 3600
                }))
            }),
        );
        let base = spawn(app).await;
        let endpoints = test_endpoints(&base);
        let tokens = refresh(&endpoints, "refresh-1", &client()).await.unwrap();
        assert_eq!(tokens.access_token, "access-2");
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-1"));
    }

    #[tokio::test]
    async fn exchange_code_sends_pkce_verifier_and_redirect() {
        let app = Router::new().route(
            "/token",
            post(|Form(form): Form<BTreeMap<String, String>>| async move {
                assert_eq!(form["grant_type"], "authorization_code");
                assert_eq!(form["code"], "auth-code");
                assert_eq!(form["code_verifier"], "verifier-1");
                assert_eq!(form["redirect_uri"], "http://127.0.0.1:9999/callback");
                Json(json!({
                    "access_token": "access-3",
                    "refresh_token": "refresh-3",
                    "expires_in": 60
                }))
            }),
        );
        let base = spawn(app).await;
        let endpoints = test_endpoints(&base);
        let tokens = exchange_code(
            &endpoints,
            "auth-code",
            "verifier-1",
            "http://127.0.0.1:9999/callback",
            &client(),
        )
        .await
        .unwrap();
        assert_eq!(tokens.access_token, "access-3");
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-3"));
    }

    fn test_endpoints(base: &str) -> OAuthEndpoints {
        OAuthEndpoints {
            client_id: "test-client".to_string(),
            client_secret: Some("test-secret".to_string()),
            authorize_url: None,
            device_authorization_url: None,
            token_url: format!("{base}/token"),
            scopes: vec!["openid".to_string()],
            extra_authorize_params: Vec::new(),
            redirect_uri: None,
            callback_port: None,
        }
    }
}
