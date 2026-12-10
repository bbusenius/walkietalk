//! walkietalk's own sign-in to the Grok plan, used by the xAI speech backends.
//!
//! `walkietalk login` runs an OAuth 2.0 authorization-code flow with PKCE
//! against auth.x.ai and saves the grant in `xai-token.json` in the settings
//! directory. Every use reads that file. A token near expiry is refreshed
//! while holding `xai-token.lock`, and the file is read again under the lock,
//! so concurrent walkietalk processes never spend a rotating refresh token
//! twice.

use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::credentials::Secret;
use crate::http;

const ISSUER: &str = "https://auth.x.ai";
const ISSUER_HOST: &str = "auth.x.ai";
/// The public OAuth client of the Grok CLI, which is allowed the speech scopes.
const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const CALLBACK_PORT: u16 = 56121;
const CALLBACK_PATH: &str = "/callback";
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
/// Bounds every token request, and so how long the refresh lock is held.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
/// Refresh this long before the stated expiry.
const SKEW: jiff::SignedDuration = jiff::SignedDuration::from_secs(120);
const MAX_FILE: u64 = 64 * 1024;
const MAX_RESPONSE: usize = 64 * 1024;
pub const FILE_NAME: &str = "xai-token.json";
const LOCK_NAME: &str = "xai-token.lock";

/// The plan sign-in is missing, invalid, or was refused; only signing in
/// again can fix it.
#[derive(Debug, thiserror::Error)]
#[error("{0}; run `walkietalk login`")]
pub struct SignInNeeded(String);

impl SignInNeeded {
    pub fn new(what: impl Into<String>) -> SignInNeeded {
        SignInNeeded(what.into())
    }
}

fn sign_in_needed(what: impl Into<String>) -> anyhow::Error {
    SignInNeeded::new(what).into()
}

/// The saved grant. Never printed.
#[derive(Serialize, Deserialize)]
struct Grant {
    access_token: String,
    refresh_token: String,
    /// RFC 3339; absent when the server gave no expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
    token_endpoint: String,
    client_id: String,
}

impl Grant {
    fn expires_at(&self) -> Option<jiff::Timestamp> {
        self.expires_at.as_deref().and_then(|t| t.parse().ok())
    }

    /// Usable for at least the skew. A token without an expiry is used
    /// until the server refuses it.
    fn current(&self) -> bool {
        self.expires_at()
            .is_none_or(|expires| jiff::Timestamp::now() + SKEW < expires)
    }
}

#[derive(Debug, Clone)]
pub struct PlanLogin {
    path: PathBuf,
    /// Tests use local endpoints; real sign-ins only talk to auth.x.ai.
    any_endpoint: bool,
}

impl PlanLogin {
    pub fn locate() -> PlanLogin {
        PlanLogin {
            path: crate::paths::default_settings_dir().join(FILE_NAME),
            any_endpoint: false,
        }
    }

    #[cfg(test)]
    pub fn at(path: PathBuf) -> PlanLogin {
        PlanLogin {
            path,
            any_endpoint: true,
        }
    }

    /// A sign-in saved in `dir` whose access token is `access`, current
    /// for years, refreshed at `token_endpoint`.
    #[cfg(test)]
    pub fn saved_for_tests(dir: &Path, access: &str, token_endpoint: &str) -> PlanLogin {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(FILE_NAME);
        let grant = serde_json::json!({
            "access_token": access,
            "refresh_token": "refresh-1",
            "expires_at": "2999-01-01T00:00:00Z",
            "token_endpoint": token_endpoint,
            "client_id": "client",
        });
        std::fs::write(&path, grant.to_string()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        PlanLogin::at(path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn endpoint_ok(&self, url: &str) -> bool {
        if self.any_endpoint {
            return true;
        }
        reqwest::Url::parse(url).is_ok_and(|u| {
            u.scheme() == "https"
                && u.host_str() == Some(ISSUER_HOST)
                && u.port().is_none()
                && u.username().is_empty()
                && u.password().is_none()
        })
    }

    fn read(&self) -> anyhow::Result<Grant> {
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(sign_in_needed("no Grok plan sign-in"));
            }
            Err(_) => bail!(
                "cannot open the Grok plan sign-in {}; it must be a regular file, not a symlink",
                self.path.display()
            ),
        };
        let meta = file
            .metadata()
            .context("cannot inspect the Grok plan sign-in")?;
        if !meta.file_type().is_file()
            || meta.uid() != crate::sys::current_uid()
            || meta.mode() & 0o077 != 0
        {
            bail!(
                "the Grok plan sign-in {} must be a regular file owned by you with no group or other access (chmod 600)",
                self.path.display()
            );
        }
        anyhow::ensure!(
            meta.len() <= MAX_FILE,
            "the Grok plan sign-in file is unexpectedly large"
        );
        let mut text = String::new();
        (&mut file)
            .take(MAX_FILE)
            .read_to_string(&mut text)
            .context("cannot read the Grok plan sign-in")?;
        let grant: Grant = serde_json::from_str(&text)
            .map_err(|_| sign_in_needed("the Grok plan sign-in file is invalid"))?;
        if !valid_token(&grant.access_token)
            || !valid_token(&grant.refresh_token)
            || grant.client_id.is_empty()
        {
            return Err(sign_in_needed("the Grok plan sign-in file is incomplete"));
        }
        if !self.endpoint_ok(&grant.token_endpoint) {
            return Err(sign_in_needed(format!(
                "the Grok plan sign-in is not for {ISSUER}"
            )));
        }
        Ok(grant)
    }

    /// Confirm a usable sign-in exists, without network access.
    pub fn check(&self) -> anyhow::Result<()> {
        self.read().map(|_| ())
    }

    /// Describe the saved sign-in, without network access or secrets.
    pub fn status(&self) -> anyhow::Result<String> {
        let grant = self.read()?;
        let token = match grant.expires_at() {
            Some(expires) if grant.current() => format!("access token current until {expires}"),
            Some(_) => "access token expired; it will be refreshed on first use".into(),
            None => "access token has no stated expiry; it is refreshed if refused".into(),
        };
        Ok(format!(
            "signed in to the Grok plan at {ISSUER} ({}); {token}",
            self.path.display()
        ))
    }

    /// A current access token, refreshing it first if it is about to expire.
    pub async fn token(&self, client: &reqwest::Client) -> anyhow::Result<Secret> {
        let grant = self.read()?;
        if grant.current() {
            return Ok(Secret::new(grant.access_token));
        }
        self.renew(client, None).await
    }

    /// A new access token after the server refused `rejected`. If another
    /// process has already replaced it, that token is used instead.
    pub async fn refresh(
        &self,
        client: &reqwest::Client,
        rejected: &Secret,
    ) -> anyhow::Result<Secret> {
        self.renew(client, Some(rejected.expose().to_string()))
            .await
    }

    /// The exchange runs to completion in its own task even if the caller
    /// gives up, so a rotated refresh token is always saved.
    async fn renew(
        &self,
        client: &reqwest::Client,
        rejected: Option<String>,
    ) -> anyhow::Result<Secret> {
        let (this, client) = (self.clone(), client.clone());
        tokio::spawn(async move { this.renew_locked(&client, rejected.as_deref()).await })
            .await
            .map_err(|_| anyhow::anyhow!("the Grok plan sign-in refresh failed"))?
    }

    async fn renew_locked(
        &self,
        client: &reqwest::Client,
        rejected: Option<&str>,
    ) -> anyhow::Result<Secret> {
        let _lock = self.lock().await?;
        let grant = self.read()?;
        if grant.current() && rejected != Some(grant.access_token.as_str()) {
            return Ok(Secret::new(grant.access_token));
        }
        let response = client
            .post(&grant.token_endpoint)
            .timeout(TOKEN_TIMEOUT)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", grant.refresh_token.as_str()),
                ("client_id", grant.client_id.as_str()),
            ])
            .send()
            .await
            .map_err(|err| {
                anyhow::anyhow!("Grok plan sign-in refresh {}", http::without_url(&err))
            })?;
        let status = response.status().as_u16();
        if matches!(status, 400 | 401 | 403) {
            return Err(sign_in_needed(format!(
                "the Grok plan sign-in was refused (HTTP {status})"
            )));
        }
        if !response.status().is_success() {
            bail!("the Grok plan sign-in could not be refreshed (HTTP {status}); try again later");
        }
        let payload = http::json(response, MAX_RESPONSE, "Grok plan sign-in refresh").await?;
        let fresh = grant_from(
            &payload,
            Some(&grant.refresh_token),
            grant.token_endpoint,
            grant.client_id,
        )?;
        self.write(&fresh)?;
        Ok(Secret::new(fresh.access_token))
    }

    /// Hold the sibling lock file until the guard drops.
    async fn lock(&self) -> anyhow::Result<std::fs::File> {
        let dir = self.dir()?;
        let path = dir.join(LOCK_NAME);
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)?;
            file.lock()?;
            Ok::<_, std::io::Error>(file)
        })
        .await
        .context("the Grok plan sign-in lock failed")?
        .context("cannot lock the Grok plan sign-in")
    }

    /// The directory holding the token, created private if missing.
    fn dir(&self) -> anyhow::Result<PathBuf> {
        let dir = self
            .path
            .parent()
            .context("the Grok plan sign-in path has no directory")?
            .to_path_buf();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(dir)
    }

    /// Replace the file atomically; it is never visible half-written or
    /// with wider permissions.
    fn write(&self, grant: &Grant) -> anyhow::Result<()> {
        let dir = self.dir()?;
        let save = || -> std::io::Result<()> {
            let mut tmp = tempfile::Builder::new()
                .prefix(".xai-token.")
                .suffix(".tmp")
                .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
                .tempfile_in(&dir)?;
            tmp.write_all(serde_json::to_string_pretty(grant)?.as_bytes())?;
            tmp.write_all(b"\n")?;
            tmp.as_file().sync_all()?;
            tmp.persist(&self.path).map_err(|e| e.error)?;
            std::fs::File::open(&dir)?.sync_all()
        };
        save().context("cannot save the Grok plan sign-in")
    }

    /// Sign in with a browser and save the grant.
    pub async fn sign_in(&self, open_browser: bool) -> anyhow::Result<()> {
        let client = http::client(Duration::from_secs(10));
        self.sign_in_with(&client, ISSUER, &[CALLBACK_PORT, 0], |url| {
            crate::ui::status!("Open this address to sign in to your Grok plan:\n\n  {url}\n");
            if open_browser {
                open_in_browser(url);
            }
            crate::ui::status!("Waiting for the browser...");
        })
        .await
    }

    async fn sign_in_with(
        &self,
        client: &reqwest::Client,
        issuer: &str,
        ports: &[u16],
        show: impl FnOnce(&str),
    ) -> anyhow::Result<()> {
        let (authorize, token_endpoint) = self.discover(client, issuer).await?;
        let listener = bind(ports).await?;
        let redirect = format!(
            "http://127.0.0.1:{}{CALLBACK_PATH}",
            listener.local_addr()?.port()
        );
        let verifier = random_text(32)?;
        let state = random_text(16)?;
        let url = reqwest::Url::parse_with_params(
            &authorize,
            [
                ("response_type", "code"),
                ("client_id", CLIENT_ID),
                ("redirect_uri", redirect.as_str()),
                ("scope", SCOPE),
                ("state", state.as_str()),
                ("code_challenge", challenge(&verifier).as_str()),
                ("code_challenge_method", "S256"),
            ],
        )
        .context("invalid authorization endpoint")?;
        show(url.as_str());
        let code = tokio::time::timeout(SIGN_IN_TIMEOUT, callback(&listener, &state))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "no sign-in arrived within {} minutes; run `walkietalk login` again",
                    SIGN_IN_TIMEOUT.as_secs() / 60
                )
            })??;
        drop(listener);

        let response = client
            .post(&token_endpoint)
            .timeout(TOKEN_TIMEOUT)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", redirect.as_str()),
                ("client_id", CLIENT_ID),
                ("code_verifier", verifier.as_str()),
            ])
            .send()
            .await
            .map_err(|err| anyhow::anyhow!("Grok plan sign-in {}", http::without_url(&err)))?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            bail!("the Grok plan sign-in was refused (HTTP {status}); details withheld");
        }
        let payload = http::json(response, MAX_RESPONSE, "Grok plan sign-in").await?;
        let grant = grant_from(&payload, None, token_endpoint, CLIENT_ID.into())?;
        let _lock = self.lock().await?;
        self.write(&grant)
    }

    /// The authorization and token endpoints, which must belong to the issuer.
    async fn discover(
        &self,
        client: &reqwest::Client,
        issuer: &str,
    ) -> anyhow::Result<(String, String)> {
        let url = format!("{issuer}/.well-known/openid-configuration");
        let response = client
            .get(&url)
            .timeout(TOKEN_TIMEOUT)
            .send()
            .await
            .map_err(|err| anyhow::anyhow!("Grok sign-in discovery {}", http::without_url(&err)))?;
        if !response.status().is_success() {
            bail!(
                "Grok sign-in discovery failed (HTTP {})",
                response.status().as_u16()
            );
        }
        let doc = http::json(response, MAX_RESPONSE, "Grok sign-in discovery").await?;
        let endpoint = |key: &str| {
            doc.get(key)
                .and_then(Value::as_str)
                .filter(|u| self.endpoint_ok(u))
                .map(String::from)
                .with_context(|| format!("Grok sign-in discovery gave no {ISSUER} {key}"))
        };
        Ok((
            endpoint("authorization_endpoint")?,
            endpoint("token_endpoint")?,
        ))
    }
}

/// Build a grant from a token response. A refresh may keep the previous
/// refresh token; a new sign-in must return one.
fn grant_from(
    payload: &Value,
    previous_refresh: Option<&str>,
    token_endpoint: String,
    client_id: String,
) -> anyhow::Result<Grant> {
    let field = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|t| valid_token(t))
    };
    let access = field("access_token")
        .ok_or_else(|| sign_in_needed("the Grok plan sign-in returned no access token"))?;
    let refresh = field("refresh_token")
        .or(previous_refresh)
        .ok_or_else(|| sign_in_needed("the Grok plan sign-in returned no refresh token"))?;
    let expires = payload
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|s| *s > 0.0 && *s < 1e8)
        .map(|s| jiff::Timestamp::now() + jiff::SignedDuration::from_secs(s as i64))
        .or_else(|| jwt_expiry(access));
    Ok(Grant {
        access_token: access.into(),
        refresh_token: refresh.into(),
        expires_at: expires.map(|t| t.to_string()),
        token_endpoint,
        client_id,
    })
}

/// The `exp` claim of a JWT access token, if it is one.
fn jwt_expiry(token: &str) -> Option<jiff::Timestamp> {
    let payload = token.split('.').nth(1)?;
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    jiff::Timestamp::from_second(claims.get("exp")?.as_i64()?).ok()
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| (33..=126).contains(&b))
}

/// URL-safe text from `bytes` random bytes.
fn random_text(bytes: usize) -> anyhow::Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|_| anyhow::anyhow!("no system randomness available"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

/// The PKCE S256 challenge for `verifier`.
fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Listen on loopback: the first port that is free, where 0 means any.
async fn bind(ports: &[u16]) -> anyhow::Result<tokio::net::TcpListener> {
    for &port in ports {
        if let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            return Ok(listener);
        }
    }
    bail!("cannot listen on 127.0.0.1 for the sign-in callback")
}

/// Wait for the browser to return to the callback and give the code.
/// A response for a different sign-in attempt ends this one.
async fn callback(listener: &tokio::net::TcpListener, state: &str) -> anyhow::Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let Ok(Ok(target)) =
            tokio::time::timeout(Duration::from_secs(10), request_target(&mut stream)).await
        else {
            continue;
        };
        let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
            reply(&mut stream, "400 Bad Request", "Bad request.").await;
            continue;
        };
        if url.path() != CALLBACK_PATH {
            reply(&mut stream, "404 Not Found", "Not found.").await;
            continue;
        }
        let param = |name: &str| {
            url.query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        if param("state").as_deref() != Some(state) {
            reply(
                &mut stream,
                "400 Bad Request",
                "This sign-in does not match; try again.",
            )
            .await;
            bail!("the sign-in response did not match this request; run `walkietalk login` again");
        }
        if param("error").is_some() {
            reply(&mut stream, "200 OK", "Sign-in was not completed.").await;
            bail!("the Grok plan sign-in was declined or failed; run `walkietalk login` again");
        }
        let Some(code) = param("code").filter(|c| !c.is_empty()) else {
            reply(&mut stream, "400 Bad Request", "No authorization code.").await;
            bail!("the sign-in response had no authorization code; run `walkietalk login` again");
        };
        reply(
            &mut stream,
            "200 OK",
            "Signed in to walkietalk. You can close this tab.",
        )
        .await;
        return Ok(code);
    }
}

/// The target of an HTTP GET request line.
async fn request_target(stream: &mut tokio::net::TcpStream) -> anyhow::Result<String> {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(2).any(|w| w == b"\r\n") {
        let n = stream.read(&mut buf).await?;
        anyhow::ensure!(n > 0 && head.len() + n <= 8192, "bad request");
        head.extend_from_slice(&buf[..n]);
    }
    let line = String::from_utf8_lossy(&head);
    let mut parts = line.lines().next().unwrap_or("").split(' ');
    match (parts.next(), parts.next()) {
        (Some("GET"), Some(target)) if target.starts_with('/') => Ok(target.to_string()),
        _ => bail!("bad request"),
    }
}

async fn reply(stream: &mut tokio::net::TcpStream, status: &str, text: &str) {
    let body = format!("<!doctype html><title>walkietalk</title><p>{text}</p>\n");
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn open_in_browser(url: &str) {
    let Ok(program) = which::which("xdg-open") else {
        return;
    };
    let child = std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get, routing::post};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    type Forms = Arc<Mutex<Vec<Vec<(String, String)>>>>;

    /// A token endpoint that records each form and answers with `status` and `body`.
    async fn token_server(status: u16, body: &'static str) -> (String, Forms) {
        let forms: Forms = Arc::default();
        let seen = forms.clone();
        let app = Router::new().route(
            "/token",
            post(
                move |axum::extract::Form(form): axum::extract::Form<Vec<(String, String)>>| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(form);
                        (axum::http::StatusCode::from_u16(status).unwrap(), body)
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/token"), forms)
    }

    fn save(path: &Path, expires_at: &str, token_endpoint: &str) {
        let grant = serde_json::json!({
            "access_token": "old-token",
            "refresh_token": "refresh-1",
            "expires_at": expires_at,
            "token_endpoint": token_endpoint,
            "client_id": "client",
        });
        std::fs::write(path, grant.to_string()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn saved(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn client() -> reqwest::Client {
        http::client(Duration::from_secs(1))
    }

    fn field<'a>(form: &'a [(String, String)], key: &str) -> &'a str {
        &form.iter().find(|(k, _)| k == key).unwrap().1
    }

    #[tokio::test]
    async fn current_token_is_used_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        save(&path, "2999-01-01T00:00:00Z", "http://127.0.0.1:9/unused");
        let token = PlanLogin::at(path).token(&client()).await.unwrap();
        assert_eq!(token.expose(), "old-token");
    }

    #[tokio::test]
    async fn expired_token_is_refreshed_and_saved_privately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let (url, forms) = token_server(
            200,
            r#"{"access_token":"new-token","refresh_token":"refresh-2","expires_in":3600}"#,
        )
        .await;
        save(&path, "2000-01-01T00:00:00Z", &url);
        let login = PlanLogin::at(path.clone());
        assert_eq!(login.token(&client()).await.unwrap().expose(), "new-token");

        let forms = forms.lock().unwrap();
        assert_eq!(field(&forms[0], "grant_type"), "refresh_token");
        assert_eq!(field(&forms[0], "refresh_token"), "refresh-1");
        assert_eq!(field(&forms[0], "client_id"), "client");
        let grant = saved(&path);
        assert_eq!(grant["access_token"], "new-token");
        assert_eq!(grant["refresh_token"], "refresh-2");
        assert_eq!(grant["token_endpoint"], url.as_str());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(login.status().unwrap().contains("current until"));
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[tokio::test]
    async fn refused_refresh_needs_a_new_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let (url, _) = token_server(400, r#"{"error":"invalid_grant"}"#).await;
        save(&path, "2000-01-01T00:00:00Z", &url);
        let err = PlanLogin::at(path).token(&client()).await.unwrap_err();
        assert!(err.downcast_ref::<SignInNeeded>().is_some());
        let text = err.to_string();
        assert!(
            text.contains("walkietalk login") && !text.contains("invalid_grant"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn missing_file_needs_a_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let login = PlanLogin::at(dir.path().join(FILE_NAME));
        let err = login.check().unwrap_err();
        assert!(err.downcast_ref::<SignInNeeded>().is_some());
        assert_eq!(
            err.to_string(),
            "no Grok plan sign-in; run `walkietalk login`"
        );
    }

    #[test]
    fn readable_by_others_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        save(&path, "2999-01-01T00:00:00Z", "http://127.0.0.1:9/unused");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = PlanLogin::at(path).check().unwrap_err().to_string();
        assert!(err.contains("chmod 600"), "{err}");
    }

    #[test]
    fn only_xai_endpoints_are_trusted() {
        let login = PlanLogin {
            path: PathBuf::new(),
            any_endpoint: false,
        };
        assert!(login.endpoint_ok("https://auth.x.ai/oauth2/token"));
        for url in [
            "http://auth.x.ai/oauth2/token",
            "https://auth.x.ai.example/oauth2/token",
            "https://login.example.com/oauth2/token",
            "https://auth.x.ai:8443/oauth2/token",
            "https://user@auth.x.ai/oauth2/token",
        ] {
            assert!(!login.endpoint_ok(url), "{url}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        save(
            &path,
            "2999-01-01T00:00:00Z",
            "https://login.example.com/oauth2/token",
        );
        let login = PlanLogin {
            path,
            any_endpoint: false,
        };
        let err = login.check().unwrap_err().to_string();
        assert!(err.contains("not for https://auth.x.ai"), "{err}");
    }

    #[tokio::test]
    async fn a_token_replaced_by_another_process_is_used_without_refreshing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let (url, forms) = token_server(200, r#"{"access_token":"unexpected"}"#).await;
        save(&path, "2999-01-01T00:00:00Z", &url);
        let login = PlanLogin::at(path.clone());
        // Another process holds the lock while it replaces the refused token.
        let lock = login.lock().await.unwrap();
        let waiting = {
            let login = login.clone();
            tokio::spawn(async move {
                login
                    .refresh(&client(), &Secret::new("revoked-token"))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished(), "refresh must wait for the lock");
        drop(lock);
        assert_eq!(waiting.await.unwrap().unwrap().expose(), "old-token");
        assert!(forms.lock().unwrap().is_empty());

        // Refusing the token the file holds does refresh, keeping the
        // refresh token when the server does not rotate it.
        let token = login
            .refresh(&client(), &Secret::new("old-token"))
            .await
            .unwrap();
        assert_eq!(token.expose(), "unexpected");
        assert_eq!(forms.lock().unwrap().len(), 1);
        assert_eq!(saved(&path)["refresh_token"], "refresh-1");
    }

    #[test]
    fn pkce_challenge_is_unpadded_base64url_sha256() {
        // SHA-256("abc") is ba7816bf...f20015ad (FIPS 180-2), here in
        // unpadded base64url.
        assert_eq!(
            challenge("abc"),
            "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"
        );
        let verifier = random_text(32).unwrap();
        assert_eq!(verifier.len(), 43);
        assert!(!verifier.contains('=') && !challenge(&verifier).contains('='));
    }

    #[test]
    fn expiry_falls_back_to_the_jwt_claim() {
        let claims = URL_SAFE_NO_PAD.encode(r#"{"exp":4102444800}"#);
        let jwt = format!("e30.{claims}.sig");
        let grant = grant_from(
            &serde_json::json!({"access_token": jwt, "refresh_token": "r"}),
            None,
            String::new(),
            String::new(),
        )
        .unwrap();
        assert_eq!(grant.expires_at.as_deref(), Some("2100-01-01T00:00:00Z"));
        let err = grant_from(
            &serde_json::json!({"access_token": "a"}),
            None,
            String::new(),
            String::new(),
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("refresh token"), "{err}");
    }

    /// A fake issuer: discovery, an authorize URL that is never fetched, and
    /// a token endpoint.
    async fn issuer(token_body: &'static str) -> (String, Forms) {
        let (token_url, forms) = token_server(200, token_body).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let doc = serde_json::json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": token_url,
        });
        let app = Router::new().route(
            "/.well-known/openid-configuration",
            get(move || async move { axum::Json(doc) }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, forms)
    }

    /// Play the browser: follow the redirect back with `code`, echoing the
    /// state unless `state` overrides it.
    fn browser(state: Option<&'static str>) -> impl FnOnce(&str) {
        move |authorize: &str| {
            let url = reqwest::Url::parse(authorize).unwrap();
            let param = |k: &str| {
                url.query_pairs()
                    .find(|(key, _)| key == k)
                    .unwrap()
                    .1
                    .into_owned()
            };
            assert_eq!(param("code_challenge_method"), "S256");
            assert_eq!(param("scope"), SCOPE);
            assert_eq!(param("client_id"), CLIENT_ID);
            let back = reqwest::Url::parse_with_params(
                &param("redirect_uri"),
                [
                    ("code", "the-code"),
                    ("state", state.unwrap_or(&param("state"))),
                ],
            )
            .unwrap();
            tokio::spawn(async move {
                let _ = client().get(back).send().await;
            });
        }
    }

    #[tokio::test]
    async fn sign_in_exchanges_the_code_with_the_verifier() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new").join(FILE_NAME);
        let (base, forms) =
            issuer(r#"{"access_token":"a1","refresh_token":"r1","expires_in":60}"#).await;
        let login = PlanLogin::at(path.clone());
        login
            .sign_in_with(&client(), &base, &[0], browser(None))
            .await
            .unwrap();

        let forms = forms.lock().unwrap();
        let form = &forms[0];
        assert_eq!(field(form, "grant_type"), "authorization_code");
        assert_eq!(field(form, "code"), "the-code");
        assert_eq!(field(form, "code_verifier").len(), 43);
        let grant = saved(&path);
        assert_eq!(grant["access_token"], "a1");
        assert_eq!(grant["refresh_token"], "r1");
        assert_eq!(grant["client_id"], CLIENT_ID);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        // 60 s is inside the refresh skew, so the next use refreshes.
        assert!(login.status().unwrap().contains("expired"));
    }

    #[tokio::test]
    async fn sign_in_with_the_wrong_state_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let (base, forms) = issuer(r#"{"access_token":"a1","refresh_token":"r1"}"#).await;
        let err = PlanLogin::at(path.clone())
            .sign_in_with(&client(), &base, &[0], browser(Some("forged")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("did not match"), "{err}");
        assert!(forms.lock().unwrap().is_empty());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn sign_in_needs_a_refresh_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let (base, _) = issuer(r#"{"access_token":"a1"}"#).await;
        let err = PlanLogin::at(path.clone())
            .sign_in_with(&client(), &base, &[0], browser(None))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no refresh token"), "{err}");
        assert!(!path.exists());
    }
}
