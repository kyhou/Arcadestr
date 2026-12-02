//! Google OAuth 2.0 for installed apps: authorization code + PKCE with a
//! loopback redirect, as documented for Google "Desktop app" clients.
//!
//! Only the `drive.appdata` scope is requested and no refresh token is asked
//! for; the access token lives in memory for a single create/restore session.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::TryRng;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use zeroize::Zeroizing;

pub const DRIVE_APPDATA_SCOPE: &str = "https://www.googleapis.com/auth/drive.appdata";
pub const GOOGLE_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

const CLIENT_ID_ENV: &str = "ARCADESTR_GOOGLE_CLIENT_ID";
const CLIENT_SECRET_ENV: &str = "ARCADESTR_GOOGLE_CLIENT_SECRET";
const MAX_REQUEST_BYTES: usize = 8 * 1024;
/// Tokens are treated as expired slightly early to avoid mid-request expiry.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

#[derive(Debug, Error, PartialEq, Eq)]
pub enum OAuthError {
    #[error("Google sign-in is not configured in this build")]
    NotConfigured,
    #[error("Google sign-in was cancelled or denied")]
    Denied,
    #[error("Google returned an error: {0}")]
    Provider(String),
    #[error("Could not start the local sign-in listener: {0}")]
    Listener(String),
    #[error("Google token request failed: {0}")]
    Token(String),
    #[error("Secure random generation failed")]
    Random,
}

/// OAuth client credentials. For Google "Desktop app" clients the secret is
/// not confidential (it ships inside the binary); PKCE protects the flow.
#[derive(Clone)]
pub struct GoogleOAuthConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
}

impl GoogleOAuthConfig {
    /// Runtime environment overrides the values embedded at build time.
    pub fn from_env() -> Option<Self> {
        let client_id = std::env::var(CLIENT_ID_ENV)
            .ok()
            .or_else(|| option_env!("ARCADESTR_GOOGLE_CLIENT_ID").map(str::to_string))
            .filter(|value| !value.trim().is_empty())?;
        let client_secret = std::env::var(CLIENT_SECRET_ENV)
            .ok()
            .or_else(|| option_env!("ARCADESTR_GOOGLE_CLIENT_SECRET").map(str::to_string))
            .filter(|value| !value.trim().is_empty());
        Some(Self {
            client_id,
            client_secret,
        })
    }
}

pub struct Pkce {
    pub verifier: Zeroizing<String>,
    pub challenge: String,
}

pub fn generate_pkce() -> Result<Pkce, OAuthError> {
    let verifier = Zeroizing::new(URL_SAFE_NO_PAD.encode(random_bytes::<32>()?));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok(Pkce {
        verifier,
        challenge,
    })
}

pub fn generate_state() -> Result<String, OAuthError> {
    Ok(URL_SAFE_NO_PAD.encode(random_bytes::<16>()?))
}

fn random_bytes<const N: usize>() -> Result<[u8; N], OAuthError> {
    let mut bytes = [0u8; N];
    rand::rng()
        .try_fill_bytes(&mut bytes)
        .map_err(|_| OAuthError::Random)?;
    Ok(bytes)
}

pub fn authorization_url(
    config: &GoogleOAuthConfig,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> Result<String, OAuthError> {
    let mut url = url::Url::parse(GOOGLE_AUTH_ENDPOINT)
        .map_err(|error| OAuthError::Provider(error.to_string()))?;
    url.query_pairs_mut()
        .append_pair("client_id", &config.client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", DRIVE_APPDATA_SCOPE)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("access_type", "online")
        .append_pair("prompt", "select_account");
    Ok(url.into())
}

/// Outcome of one HTTP request received on the loopback listener.
#[derive(PartialEq, Eq)]
pub enum RedirectOutcome {
    Code(Zeroizing<String>),
    Denied,
    ProviderError(String),
    /// Unrelated request (favicon, probe, wrong `state`): answer and keep waiting.
    Ignore,
}

impl std::fmt::Debug for RedirectOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Code(_) => "Code([redacted])",
            Self::Denied => "Denied",
            Self::ProviderError(_) => "ProviderError",
            Self::Ignore => "Ignore",
        })
    }
}

/// Interpret the request line of a loopback redirect. Requests whose `state`
/// does not match are ignored, so another local process cannot abort or
/// hijack the flow by guessing the port.
pub fn parse_redirect_request(request_line: &str, expected_state: &str) -> RedirectOutcome {
    let mut parts = request_line.split_whitespace();
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return RedirectOutcome::Ignore;
    };
    if !target.starts_with("/?") {
        return RedirectOutcome::Ignore;
    }
    let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
        return RedirectOutcome::Ignore;
    };
    if url.path() != "/" {
        return RedirectOutcome::Ignore;
    }
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" if code.is_none() => code = Some(Zeroizing::new(value.into_owned())),
            "state" if state.is_none() => state = Some(value.into_owned()),
            "error" if error.is_none() => error = Some(value.into_owned()),
            "code" | "state" | "error" => return RedirectOutcome::Ignore,
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return RedirectOutcome::Ignore;
    }
    if code.is_some() && error.is_some() {
        return RedirectOutcome::Ignore;
    }
    match (code, error) {
        (_, Some(error)) if error == "access_denied" => RedirectOutcome::Denied,
        (_, Some(_)) => RedirectOutcome::ProviderError("authorization failed".into()),
        (Some(code), None) if !code.is_empty() => RedirectOutcome::Code(code),
        _ => RedirectOutcome::Ignore,
    }
}

/// One-shot HTTP listener on `127.0.0.1:<random port>` that receives the
/// OAuth redirect.
pub struct LoopbackRedirect {
    listener: TcpListener,
    redirect_uri: String,
}

impl LoopbackRedirect {
    pub async fn bind() -> Result<Self, OAuthError> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| OAuthError::Listener(error.to_string()))?;
        let port = listener
            .local_addr()
            .map_err(|error| OAuthError::Listener(error.to_string()))?
            .port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}"),
        })
    }

    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Wait until the browser delivers the authorization code. Callers bound
    /// this with their own timeout/cancellation.
    pub async fn wait_for_code(
        self,
        expected_state: &str,
    ) -> Result<Zeroizing<String>, OAuthError> {
        loop {
            let (mut stream, _) = self
                .listener
                .accept()
                .await
                .map_err(|error| OAuthError::Listener(error.to_string()))?;
            let request_line = match read_request_line(&mut stream).await {
                Some(line) => line,
                None => continue,
            };
            let outcome = parse_redirect_request(&request_line, expected_state);
            let (status, body) = match &outcome {
                RedirectOutcome::Code(_) => (
                    "200 OK",
                    "Arcadestr received your Google authorization. You can close this tab and return to Arcadestr.",
                ),
                RedirectOutcome::Denied | RedirectOutcome::ProviderError(_) => (
                    "200 OK",
                    "Google authorization was not completed. You can close this tab and return to Arcadestr.",
                ),
                RedirectOutcome::Ignore => ("404 Not Found", "Not found."),
            };
            let page = format!(
                "<!doctype html><meta charset=\"utf-8\"><title>Arcadestr</title><p style=\"font-family:sans-serif\">{body}</p>"
            );
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{page}",
                page.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            match outcome {
                RedirectOutcome::Code(code) => return Ok(code),
                RedirectOutcome::Denied => return Err(OAuthError::Denied),
                RedirectOutcome::ProviderError(error) => return Err(OAuthError::Provider(error)),
                RedirectOutcome::Ignore => continue,
            }
        }
    }
}

async fn read_request_line(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let read = async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..n]);
            if buffer.windows(2).any(|w| w == b"\r\n") || buffer.len() >= MAX_REQUEST_BYTES {
                break;
            }
        }
        Some(())
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .ok()??;
    let text = String::from_utf8_lossy(&buffer);
    text.lines().next().map(str::to_string)
}

/// In-memory access token for one Google session.
#[derive(Clone)]
pub struct AccessToken {
    secret: Zeroizing<String>,
    expires_at: Instant,
}

impl AccessToken {
    pub fn new(secret: String, expires_in: Duration) -> Self {
        Self {
            secret: Zeroizing::new(secret),
            expires_at: Instant::now() + expires_in.saturating_sub(EXPIRY_MARGIN),
        }
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct TokenErrorResponse {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

pub async fn exchange_code(
    http: &reqwest::Client,
    config: &GoogleOAuthConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<AccessToken, OAuthError> {
    exchange_code_at(
        GOOGLE_TOKEN_ENDPOINT,
        http,
        config,
        code,
        verifier,
        redirect_uri,
    )
    .await
}

pub async fn exchange_code_at(
    token_endpoint: &str,
    http: &reqwest::Client,
    config: &GoogleOAuthConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<AccessToken, OAuthError> {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", config.client_id.as_str()),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
    ];
    if let Some(secret) = config.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let response = http
        .post(token_endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|error| OAuthError::Token(error.without_url().to_string()))?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|error| OAuthError::Token(error.without_url().to_string()))?;
    if !status.is_success() {
        let detail = serde_json::from_slice::<TokenErrorResponse>(&body)
            .map(|e| e.error_description.unwrap_or(e.error))
            .unwrap_or_else(|_| status.to_string());
        return Err(OAuthError::Token(detail));
    }
    let token: TokenResponse = serde_json::from_slice(&body)
        .map_err(|_| OAuthError::Token("malformed response".into()))?;
    // Google may grant a subset of the requested scopes when the user
    // unticks a checkbox on the consent screen.
    if let Some(scope) = token.scope.as_deref() {
        if !scope.split_whitespace().any(|s| s == DRIVE_APPDATA_SCOPE) {
            return Err(OAuthError::Token(
                "Google Drive app-data access was not granted".into(),
            ));
        }
    }
    if token.access_token.is_empty() {
        return Err(OAuthError::Token("empty access token".into()));
    }
    Ok(AccessToken::new(
        token.access_token,
        Duration::from_secs(token.expires_in.unwrap_or(3600)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> GoogleOAuthConfig {
        GoogleOAuthConfig {
            client_id: "client.apps.googleusercontent.com".into(),
            client_secret: Some("not-really-secret".into()),
        }
    }

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        let pkce = generate_pkce().expect("pkce");
        assert!(pkce.verifier.len() >= 43, "RFC 7636 minimum length");
        assert_eq!(
            pkce.challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()))
        );
        assert_ne!(generate_state().expect("a"), generate_state().expect("b"));
    }

    #[test]
    fn authorization_url_requests_only_appdata_with_pkce() {
        let url = url::Url::parse(
            &authorization_url(&config(), "http://127.0.0.1:5000", "challenge", "state123")
                .expect("auth url"),
        )
        .expect("url");
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs["scope"], DRIVE_APPDATA_SCOPE);
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert_eq!(pairs["state"], "state123");
        assert_eq!(pairs["redirect_uri"], "http://127.0.0.1:5000");
        assert_eq!(pairs["access_type"], "online");
        assert!(!url.as_str().contains("not-really-secret"));
    }

    #[test]
    fn redirect_with_matching_state_yields_code() {
        assert_eq!(
            parse_redirect_request("GET /?state=s1&code=abc%2F1 HTTP/1.1", "s1"),
            RedirectOutcome::Code(Zeroizing::new("abc/1".into()))
        );
    }

    #[test]
    fn redirect_with_wrong_or_missing_state_is_ignored() {
        assert_eq!(
            parse_redirect_request("GET /?state=evil&code=abc HTTP/1.1", "s1"),
            RedirectOutcome::Ignore
        );
        assert_eq!(
            parse_redirect_request("GET /?code=abc HTTP/1.1", "s1"),
            RedirectOutcome::Ignore
        );
        assert_eq!(
            parse_redirect_request("GET /?state=evil&error=access_denied HTTP/1.1", "s1"),
            RedirectOutcome::Ignore
        );
    }

    #[test]
    fn unrelated_requests_are_ignored() {
        for line in [
            "GET /favicon.ico HTTP/1.1",
            "POST /?state=s1&code=abc HTTP/1.1",
            "garbage",
            "",
            "GET /?state=s1&code= HTTP/1.1",
            "GET /?state=s1&state=s1&code=a HTTP/1.1",
            "GET /?state=s1&code=a&code=b HTTP/1.1",
            "GET /?state=s1&code=a&error=access_denied HTTP/1.1",
        ] {
            assert_eq!(
                parse_redirect_request(line, "s1"),
                RedirectOutcome::Ignore,
                "{line}"
            );
        }
    }

    #[test]
    fn provider_errors_are_reported() {
        assert_eq!(
            parse_redirect_request("GET /?state=s1&error=access_denied HTTP/1.1", "s1"),
            RedirectOutcome::Denied
        );
        assert_eq!(
            parse_redirect_request("GET /?state=s1&error=server_error HTTP/1.1", "s1"),
            RedirectOutcome::ProviderError("authorization failed".into())
        );
    }

    #[tokio::test]
    async fn loopback_listener_skips_probes_and_returns_code() {
        let redirect = LoopbackRedirect::bind().await.expect("bind");
        let addr = redirect
            .redirect_uri()
            .trim_start_matches("http://")
            .to_string();
        let waiter = tokio::spawn(async move { redirect.wait_for_code("st").await });

        let send = |path: &'static str| {
            let addr = addr.clone();
            async move {
                let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
                stream
                    .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                    .await
                    .expect("write");
                let mut response = String::new();
                let _ = stream.read_to_string(&mut response).await;
                response
            }
        };
        assert!(send("/favicon.ico").await.starts_with("HTTP/1.1 404"));
        assert!(send("/?state=wrong&code=x")
            .await
            .starts_with("HTTP/1.1 404"));
        assert!(send("/?state=st&code=good")
            .await
            .starts_with("HTTP/1.1 200"));

        let code = waiter.await.expect("join").expect("code");
        assert_eq!(code.as_str(), "good");
    }

    async fn token_server(
        status: u16,
        body: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        use axum::{routing::post, Router};
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let app = Router::new().route(
            "/token",
            post(move |form: String| {
                let tx = tx.clone();
                async move {
                    if let Some(tx) = tx.lock().ok().and_then(|mut guard| guard.take()) {
                        let _ = tx.send(form);
                    }
                    (
                        axum::http::StatusCode::from_u16(status).expect("status"),
                        body,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/token"), rx)
    }

    #[tokio::test]
    async fn code_exchange_sends_verifier_and_parses_token() {
        let (endpoint, form) = token_server(
            200,
            r#"{"access_token":"ya29.token","expires_in":3599,"scope":"https://www.googleapis.com/auth/drive.appdata","token_type":"Bearer"}"#,
        )
        .await;
        let token = exchange_code_at(
            &endpoint,
            &reqwest::Client::new(),
            &config(),
            "the-code",
            "the-verifier",
            "http://127.0.0.1:1",
        )
        .await
        .expect("token");
        assert_eq!(token.secret(), "ya29.token");
        assert!(!token.is_expired());
        let form = form.await.expect("form");
        assert!(form.contains("code_verifier=the-verifier"));
        assert!(form.contains("grant_type=authorization_code"));
    }

    #[tokio::test]
    async fn code_exchange_rejects_missing_scope_and_errors() {
        let (endpoint, _) = token_server(
            200,
            r#"{"access_token":"t","expires_in":3599,"scope":"openid"}"#,
        )
        .await;
        let result = exchange_code_at(
            &endpoint,
            &reqwest::Client::new(),
            &config(),
            "c",
            "v",
            "http://127.0.0.1:1",
        )
        .await;
        assert!(matches!(result, Err(OAuthError::Token(_))));

        let (endpoint, _) = token_server(
            400,
            r#"{"error":"invalid_grant","error_description":"Bad Request"}"#,
        )
        .await;
        let result = exchange_code_at(
            &endpoint,
            &reqwest::Client::new(),
            &config(),
            "c",
            "v",
            "http://127.0.0.1:1",
        )
        .await;
        assert_eq!(result.err(), Some(OAuthError::Token("Bad Request".into())));
    }
}
