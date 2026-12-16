//! OAuth for installed apps: loopback redirect with PKCE, plus token refresh.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::secrets::SecretStore;
use crate::{DriveError, ErrorKind};

pub const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const SCOPE: &str = "https://www.googleapis.com/auth/drive";
pub const REFRESH_KEY: &str = "refresh_token";
pub const SECRET_KEY: &str = "client_secret";

#[derive(Debug, Clone, PartialEq)]
pub struct Client {
    pub id: String,
    pub secret: String,
}

/// Accepts the JSON downloaded from the Google Cloud console.
pub fn parse_client_json(json: &str) -> Result<Client> {
    #[derive(Deserialize)]
    struct Inner {
        client_id: String,
        client_secret: String,
    }
    #[derive(Deserialize)]
    struct File {
        installed: Option<Inner>,
    }
    let file: File = serde_json::from_str(json).context("not a Google client JSON file")?;
    let inner = file.installed.context("the client must be of type \"Desktop app\"")?;
    Ok(Client { id: inner.client_id, secret: inner.client_secret })
}

pub const NO_CLIENT: &str = "no Google client is set up yet";
/// Where the package puts the client it was built with, if any.
pub const PACKAGED_CLIENT: &str = "/usr/share/com.segar.gdrivesync/client.json";

/// The client to use when the user supplies none: one they placed in the
/// config folder, else the one shipped with the package.
pub fn default_client() -> Option<Client> {
    [gds_core::paths::config_dir().join("client.json"), PACKAGED_CLIENT.into()]
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .find_map(|json| parse_client_json(&json).ok())
}

fn random_token() -> String {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
}

async fn token_request(url: &str, form: &[(&str, &str)]) -> std::result::Result<TokenResponse, DriveError> {
    let response = reqwest::Client::new()
        .post(url)
        .form(form)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| DriveError::new(ErrorKind::Transient, format!("sign-in server unreachable: {e}")))?;
    let status = response.status();
    let body: TokenResponse = response
        .json()
        .await
        .map_err(|e| DriveError::new(ErrorKind::Transient, format!("bad token response ({status}): {e}")))?;
    if let Some(error) = &body.error {
        let detail = body.error_description.clone().unwrap_or_default();
        let kind = if status.is_server_error() { ErrorKind::Transient } else { ErrorKind::Auth };
        return Err(DriveError::new(kind, format!("sign-in failed: {error} {detail}")));
    }
    Ok(body)
}

/// A sign-in in progress: open `url` in a browser, then call `finish`.
pub struct SignIn {
    pub url: String,
    client: Client,
    listener: TcpListener,
    redirect: String,
    state: String,
    verifier: String,
}

impl SignIn {
    pub async fn start(client: Client) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
        let state = random_token();
        let verifier = random_token();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let url = url::Url::parse_with_params(
            AUTH_URL,
            &[
                ("client_id", client.id.as_str()),
                ("redirect_uri", &redirect),
                ("response_type", "code"),
                ("scope", SCOPE),
                ("access_type", "offline"),
                ("prompt", "consent"),
                ("state", &state),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
            ],
        )?
        .to_string();
        Ok(Self { url, client, listener, redirect, state, verifier })
    }

    /// Waits for the browser redirect and returns the refresh token.
    pub async fn finish(self) -> Result<String> {
        let code = tokio::time::timeout(Duration::from_secs(300), self.wait_for_code())
            .await
            .context("sign-in timed out")??;
        let body = token_request(
            TOKEN_URL,
            &[
                ("client_id", &self.client.id),
                ("client_secret", &self.client.secret),
                ("code", &code),
                ("code_verifier", &self.verifier),
                ("grant_type", "authorization_code"),
                ("redirect_uri", &self.redirect),
            ],
        )
        .await?;
        body.refresh_token.context("Google did not return a refresh token")
    }

    async fn wait_for_code(&self) -> Result<String> {
        loop {
            let (mut socket, _) = self.listener.accept().await?;
            let mut buf = vec![0u8; 8192];
            let mut len = 0;
            while len < buf.len() {
                let n = socket.read(&mut buf[len..]).await?;
                len += n;
                if n == 0 || buf[..len].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&buf[..len]);
            let target = request.split_whitespace().nth(1).unwrap_or("/");
            let parsed = url::Url::parse(&format!("http://127.0.0.1{target}"))?;
            let get = |k: &str| parsed.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
            // Only a request carrying our state is acted on.
            let ours = get("state").as_deref() == Some(self.state.as_str());
            let message = match (ours, get("code"), get("error")) {
                (true, Some(_), _) => "Signed in. You can close this tab.",
                (true, None, Some(_)) => "Sign-in was cancelled.",
                _ => "Not found.",
            };
            let status = if ours { "200 OK" } else { "404 Not Found" };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
                message.len()
            );
            socket.write_all(response.as_bytes()).await?;
            let _ = socket.shutdown().await;
            if ours {
                if let Some(code) = get("code") {
                    return Ok(code);
                }
                bail!("sign-in was refused: {}", get("error").unwrap_or_default());
            }
        }
    }
}

/// Supplies access tokens, refreshing them shortly before they expire.
pub struct TokenSource {
    client: Client,
    store: Option<Arc<dyn SecretStore>>,
    token_url: String,
    refresh_token: String,
    cached: Mutex<Option<(String, Instant)>>,
}

impl TokenSource {
    pub fn new(client: Client, refresh_token: String, store: Option<Arc<dyn SecretStore>>) -> Self {
        Self { client, store, token_url: TOKEN_URL.into(), refresh_token, cached: Mutex::new(None) }
    }

    /// A fixed token, for tests against a fake server.
    pub fn fixed(token: &str) -> Self {
        let source = Self::new(Client { id: String::new(), secret: String::new() }, String::new(), None);
        Self {
            cached: Mutex::new(Some((token.into(), Instant::now() + Duration::from_secs(1 << 30)))),
            ..source
        }
    }

    pub async fn access_token(&self) -> std::result::Result<String, DriveError> {
        let mut cached = self.cached.lock().await;
        if let Some((token, expiry)) = cached.as_ref()
            && Instant::now() < *expiry {
                return Ok(token.clone());
            }
        let body = token_request(
            &self.token_url,
            &[
                ("client_id", &self.client.id),
                ("client_secret", &self.client.secret),
                ("refresh_token", &self.refresh_token),
                ("grant_type", "refresh_token"),
            ],
        )
        .await?;
        let token = body
            .access_token
            .ok_or_else(|| DriveError::new(ErrorKind::Auth, "no access token returned"))?;
        // Google may rotate the refresh token.
        if let (Some(store), Some(new)) = (&self.store, &body.refresh_token) {
            let _ = store.set(REFRESH_KEY, new).await;
        }
        let lifetime = body.expires_in.unwrap_or(3600).saturating_sub(300).max(30);
        *cached = Some((token.clone(), Instant::now() + Duration::from_secs(lifetime)));
        Ok(token)
    }

    pub async fn invalidate(&self) {
        if !self.refresh_token.is_empty() {
            *self.cached.lock().await = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loopback_checks_state() {
        let client = Client { id: "id".into(), secret: "s".into() };
        let sign_in = SignIn::start(client).await.unwrap();
        assert!(sign_in.url.contains("code_challenge_method=S256"));
        let base = sign_in.redirect.clone();
        let state = sign_in.state.clone();
        let browser = tokio::spawn(async move {
            let wrong = reqwest::get(format!("{base}/?state=nope&code=evil")).await.unwrap();
            assert_eq!(wrong.status(), 404);
            reqwest::get(format!("{base}/?state={state}&code=good")).await.unwrap();
        });
        assert_eq!(sign_in.wait_for_code().await.unwrap(), "good");
        browser.await.unwrap();
    }

    #[test]
    fn client_json() {
        let c = parse_client_json(r#"{"installed":{"client_id":"a","client_secret":"b"}}"#).unwrap();
        assert_eq!(c, Client { id: "a".into(), secret: "b".into() });
        assert!(parse_client_json(r#"{"web":{}}"#).is_err());
    }
}
