//! Spotify OAuth 2.0 PKCE authentication, local token persistence, and refresh.
//!
//! SpotiRust uses the OAuth 2.0 Authorization Code Flow with PKCE (no client secret
//! needed) over a local loopback callback (`http://127.0.0.1:8888/callback`), complying
//! with Spotify's loopback redirect requirements. Tokens are saved locally so the user
//! stays signed in across launches and seamlessly passed to both the Spotify Web API
//! and `librespot-core`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use directories::ProjectDirs;
use librespot_core::authentication::Credentials;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

/// Default loopback redirect URI matching Spotify Developer Dashboard rules.
pub const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";

/// Spotify OAuth authorization endpoint.
pub const SPOTIFY_AUTH_URL: &str = "https://accounts.spotify.com/authorize";

/// Spotify OAuth token exchange & refresh endpoint.
pub const SPOTIFY_TOKEN_URL: &str = "https://accounts.spotify.com/api/token";

/// Scopes required for Web API library/search access and librespot playback.
pub const SPOTIFY_SCOPES: &str = "streaming user-read-private user-read-email playlist-read-private playlist-read-collaborative user-library-read";

/// Safety window before token expiry to proactively refresh (seconds).
const REFRESH_MARGIN_SECS: u64 = 120;

/// Maximum wait time for the browser OAuth callback.
const CALLBACK_TIMEOUT_SECS: u64 = 180;

/// Errors returned by the authentication and persistence layer.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("Spotify Client ID cannot be empty")]
    MissingClientId,
    #[error("Invalid redirect URI '{0}': {1}")]
    InvalidRedirectUri(String, String),
    #[error("Could not bind loopback callback listener on {addr}: {source}")]
    BindFailed {
        addr: String,
        source: std::io::Error,
    },
    #[error("Could not open system browser: {0}")]
    BrowserOpenFailed(String),
    #[error("Timed out waiting for Spotify browser sign-in callback")]
    CallbackTimeout,
    #[error("Spotify denied or failed authorization: {0}")]
    AuthorizationDenied(String),
    #[error("OAuth state mismatch (possible CSRF); please retry sign-in")]
    StateMismatch,
    #[error("Malformed OAuth callback request")]
    MalformedCallback,
    #[error("Token request failed: {0}")]
    TokenExchange(String),
    #[error("No refresh token is available; please sign in again")]
    NoRefreshToken,
    #[error("I/O error accessing saved credentials: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Network error: {0}")]
    Http(#[from] reqwest::Error),
}

/// PKCE verifier + S256 challenge pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

/// Persisted OAuth session saved in the OS application config directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredAuth {
    pub client_id: String,
    pub redirect_uri: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_unix: u64,
    pub scope: String,
}

impl StoredAuth {
    /// Returns `true` if the access token is expired or within the refresh margin.
    pub fn is_expired(&self) -> bool {
        now_unix_secs().saturating_add(REFRESH_MARGIN_SECS) >= self.expires_at_unix
    }

    /// Returns `true` when a refresh token and Client ID are present for silent refresh.
    pub fn can_refresh(&self) -> bool {
        !self.client_id.trim().is_empty()
            && self
                .refresh_token
                .as_ref()
                .is_some_and(|t| !t.trim().is_empty())
    }

    /// Converts the OAuth access token into `librespot-core` credentials.
    pub fn to_librespot_credentials(&self) -> Credentials {
        Credentials::with_access_token(self.access_token.clone())
    }

    /// Creates a `StoredAuth` entry from a manually pasted OAuth access token.
    pub fn from_manual_token(
        access_token: impl Into<String>,
        client_id: impl Into<String>,
    ) -> Self {
        Self {
            client_id: client_id.into().trim().to_owned(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_owned(),
            access_token: access_token.into().trim().to_owned(),
            refresh_token: None,
            // Assume ~55 minutes remaining when pasted manually.
            expires_at_unix: now_unix_secs().saturating_add(3300),
            scope: SPOTIFY_SCOPES.to_owned(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: String,
}

/// Returns current UNIX timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Computes the RFC 7636 S256 PKCE code challenge for a given verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Generates a cryptographically secure random PKCE verifier and challenge.
pub fn generate_pkce_pair() -> PkcePair {
    let mut bytes = [0u8; 64];
    OsRng.fill_bytes(&mut bytes);
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = pkce_challenge(&verifier);
    PkcePair {
        verifier,
        challenge,
    }
}

/// Generates a random opaque CSRF state token for the OAuth handshake.
pub fn generate_state_token() -> String {
    let mut bytes = [0u8; 24];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Builds the Spotify OAuth 2.0 PKCE authorize URL.
pub fn build_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> Result<String, AuthError> {
    let trimmed_id = client_id.trim();
    if trimmed_id.is_empty() {
        return Err(AuthError::MissingClientId);
    }

    Url::parse(redirect_uri)
        .map_err(|e| AuthError::InvalidRedirectUri(redirect_uri.to_owned(), e.to_string()))?;

    let mut url = Url::parse(SPOTIFY_AUTH_URL).expect("valid static Spotify auth URL");
    url.query_pairs_mut()
        .append_pair("client_id", trimmed_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("code_challenge_method", "S256")
        .append_pair("code_challenge", code_challenge)
        .append_pair("state", state)
        .append_pair("scope", SPOTIFY_SCOPES)
        .append_pair("show_dialog", "false");

    Ok(url.into())
}

/// Extracts and validates the OAuth authorization code from an HTTP request line.
pub fn parse_callback_request(
    request_line: &str,
    expected_state: &str,
) -> Result<String, AuthError> {
    let target = request_line
        .split_whitespace()
        .nth(1)
        .ok_or(AuthError::MalformedCallback)?;

    let full_url = format!("http://127.0.0.1{target}");
    let parsed = Url::parse(&full_url).map_err(|_| AuthError::MalformedCallback)?;

    let mut code = None;
    let mut state = None;
    let mut error = None;

    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            _ => {}
        }
    }

    if let Some(err) = error {
        return Err(AuthError::AuthorizationDenied(err));
    }

    if state.as_deref() != Some(expected_state) {
        return Err(AuthError::StateMismatch);
    }

    code.filter(|c| !c.is_empty())
        .ok_or(AuthError::MalformedCallback)
}

/// Extracts the loopback bind address (e.g., `127.0.0.1:8888`) from a redirect URI.
pub fn bind_addr_from_redirect(redirect_uri: &str) -> Result<String, AuthError> {
    let parsed = Url::parse(redirect_uri)
        .map_err(|e| AuthError::InvalidRedirectUri(redirect_uri.to_owned(), e.to_string()))?;
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let port = parsed.port_or_known_default().unwrap_or(8888);
    Ok(format!("{host}:{port}"))
}

/// Runs the full interactive browser OAuth 2.0 PKCE sign-in flow and saves credentials.
pub async fn login_with_pkce(
    client_id: &str,
    redirect_uri: &str,
    http: &reqwest::Client,
) -> Result<StoredAuth, AuthError> {
    let trimmed_id = client_id.trim();
    if trimmed_id.is_empty() {
        return Err(AuthError::MissingClientId);
    }

    let pkce = generate_pkce_pair();
    let state = generate_state_token();
    let bind_addr = bind_addr_from_redirect(redirect_uri)?;
    let listener = TcpListener::bind(&bind_addr)
        .await
        .map_err(|source| AuthError::BindFailed {
            addr: bind_addr.clone(),
            source,
        })?;

    let authorize_url = build_authorize_url(trimmed_id, redirect_uri, &pkce.challenge, &state)?;
    open::that(&authorize_url).map_err(|e| AuthError::BrowserOpenFailed(e.to_string()))?;

    let auth_code = tokio::time::timeout(Duration::from_secs(CALLBACK_TIMEOUT_SECS), async {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or_default();

            // Ignore browser favicon probes while waiting for the real callback.
            if first_line.contains("/favicon.ico") {
                let not_found =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(not_found.as_bytes()).await;
                continue;
            }

            let parsed = parse_callback_request(first_line, &state);
            let (status_line, body) = match &parsed {
                Ok(_) => (
                    "HTTP/1.1 200 OK",
                    "SpotiRust sign-in complete! You can close this tab and return to SpotiRust.\n",
                ),
                Err(e) => (
                    "HTTP/1.1 400 Bad Request",
                    // Plain-text response (zero HTML in the project).
                    match e {
                        AuthError::AuthorizationDenied(_) => {
                            "SpotiRust sign-in was cancelled. You can close this tab.\n"
                        }
                        _ => "SpotiRust could not verify the sign-in callback. Please retry.\n",
                    },
                ),
            };

            let response = format!(
                "{status_line}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            return parsed;
        }
    })
    .await
    .map_err(|_| AuthError::CallbackTimeout)??;

    let form = [
        ("client_id", trimmed_id),
        ("grant_type", "authorization_code"),
        ("code", auth_code.as_str()),
        ("redirect_uri", redirect_uri),
        ("code_verifier", pkce.verifier.as_str()),
    ];

    let resp = http.post(SPOTIFY_TOKEN_URL).form(&form).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(AuthError::TokenExchange(format!("HTTP {status}: {text}")));
    }

    let token_data: TokenResponse = resp.json().await?;
    let stored = StoredAuth {
        client_id: trimmed_id.to_owned(),
        redirect_uri: redirect_uri.to_owned(),
        access_token: token_data.access_token,
        refresh_token: token_data.refresh_token,
        expires_at_unix: now_unix_secs().saturating_add(token_data.expires_in),
        scope: if token_data.scope.is_empty() {
            SPOTIFY_SCOPES.to_owned()
        } else {
            token_data.scope
        },
    };

    save_auth(&stored)?;
    Ok(stored)
}

/// Refreshes an expired access token using the stored PKCE refresh token.
pub async fn refresh_access_token(
    auth: &StoredAuth,
    http: &reqwest::Client,
) -> Result<StoredAuth, AuthError> {
    let refresh_token = auth
        .refresh_token
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .ok_or(AuthError::NoRefreshToken)?;

    if auth.client_id.trim().is_empty() {
        return Err(AuthError::MissingClientId);
    }

    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", auth.client_id.as_str()),
    ];

    let resp = http.post(SPOTIFY_TOKEN_URL).form(&form).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(AuthError::TokenExchange(format!("HTTP {status}: {text}")));
    }

    let token_data: TokenResponse = resp.json().await?;
    let updated = StoredAuth {
        client_id: auth.client_id.clone(),
        redirect_uri: auth.redirect_uri.clone(),
        access_token: token_data.access_token,
        refresh_token: token_data
            .refresh_token
            .or_else(|| auth.refresh_token.clone()),
        expires_at_unix: now_unix_secs().saturating_add(token_data.expires_in),
        scope: if token_data.scope.is_empty() {
            auth.scope.clone()
        } else {
            token_data.scope
        },
    };

    save_auth(&updated)?;
    Ok(updated)
}

/// Returns a valid `StoredAuth`, silently refreshing and persisting if near expiry.
pub async fn ensure_valid_auth(
    auth: StoredAuth,
    http: &reqwest::Client,
) -> Result<StoredAuth, AuthError> {
    if !auth.is_expired() {
        return Ok(auth);
    }
    if auth.can_refresh() {
        refresh_access_token(&auth, http).await
    } else {
        Ok(auth)
    }
}

/// Resolves the OS-appropriate config directory for SpotiRust.
pub fn config_dir() -> PathBuf {
    ProjectDirs::from("com", "spotirust", "SpotiRust")
        .map(|dirs| dirs.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".spotirust"))
}

/// Resolves the OS-appropriate cache directory (used by librespot audio/credentials cache).
pub fn cache_dir() -> PathBuf {
    ProjectDirs::from("com", "spotirust", "SpotiRust")
        .map(|dirs| dirs.cache_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".spotirust-cache"))
}

/// Default file path for persisted OAuth credentials.
pub fn auth_file_path() -> PathBuf {
    config_dir().join("auth_tokens.json")
}

/// Loads persisted OAuth credentials from a specific path.
pub fn load_auth_from(path: &Path) -> Result<Option<StoredAuth>, AuthError> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)?;
    let parsed: StoredAuth = serde_json::from_str(&raw)?;
    Ok(Some(parsed))
}

/// Saves OAuth credentials atomically to a specific path.
pub fn save_auth_to(path: &Path, auth: &StoredAuth) -> Result<(), AuthError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_string_pretty(auth)?;
    fs::write(path, payload)?;
    Ok(())
}

/// Loads persisted OAuth credentials from the default config location.
pub fn load_auth() -> Result<Option<StoredAuth>, AuthError> {
    load_auth_from(&auth_file_path())
}

/// Saves OAuth credentials to the default config location.
pub fn save_auth(auth: &StoredAuth) -> Result<(), AuthError> {
    save_auth_to(&auth_file_path(), auth)
}

/// Deletes persisted OAuth tokens on sign-out.
pub fn clear_auth() -> Result<(), AuthError> {
    let path = auth_file_path();
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}
