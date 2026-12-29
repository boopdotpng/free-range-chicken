use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub const AUTH_ISSUER: &str = "https://auth.openai.com";
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub const DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
pub const OAUTH_SCOPE: &str = "openid profile email offline_access";
pub const ORIGINATOR: &str = "chicken";
const JWT_AUTH_CLAIM: &str = "https://api.openai.com/auth";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredAuth {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub id_token: Option<String>,
    pub account_id: String,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    /// True if borrowed read-only from ~/.codex/auth.json (never rotate its refresh token).
    #[serde(default, skip_serializing)]
    pub borrowed_from_codex: bool,
}

#[derive(Debug, Clone)]
pub struct AuthCredentials {
    pub access_token: String,
    pub account_id: String,
    pub plan_type: Option<String>,
}

pub fn chicken_home() -> PathBuf {
    if let Ok(p) = std::env::var("CHICKEN_HOME") {
        return PathBuf::from(p);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".chicken")
}

pub fn auth_file_path() -> PathBuf {
    chicken_home().join("auth.json")
}

pub fn extract_jwt_claims(jwt: &str) -> Result<(String, Option<i64>, Option<String>)> {
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() != 3 {
        bail!("invalid JWT format (expected 3 dot-separated parts)");
    }
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .context("failed to base64url-decode JWT payload")?;
    let payload: Value = serde_json::from_slice(&payload_bytes)?;
    let auth_obj = payload
        .get(JWT_AUTH_CLAIM)
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("JWT missing '{JWT_AUTH_CLAIM}' claim"))?;
    let account_id = auth_obj
        .get("chatgpt_account_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("JWT missing chatgpt_account_id"))?
        .to_string();
    let plan_type = auth_obj
        .get("chatgpt_plan_type")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let exp = payload.get("exp").and_then(|v| v.as_i64());
    Ok((account_id, exp, plan_type))
}

fn is_expired_soon(expires_at: Option<i64>) -> bool {
    let Some(exp) = expires_at else {
        return false;
    };
    let now = Utc::now().timestamp();
    now + 120 >= exp
}

fn read_codex_fallback() -> Option<StoredAuth> {
    let path = dirs::home_dir()?.join(".codex").join("auth.json");
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let tokens = val.get("tokens")?;
    let access_token = tokens.get("access_token")?.as_str()?.to_string();
    let refresh_token = tokens
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let id_token = tokens
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let (jwt_acct, exp, _) = extract_jwt_claims(&access_token).ok()?;
    let account_id = tokens
        .get("account_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or(jwt_acct);
    Some(StoredAuth {
        access_token,
        refresh_token,
        id_token,
        account_id,
        expires_at: exp,
        updated_at: None,
        borrowed_from_codex: true,
    })
}

fn write_auth_atomic(path: &Path, auth: &StoredAuth) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_string_pretty(auth)?;
    fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Load active credentials, refreshing `~/.chicken/auth.json` under `flock` if expired.
/// Falls back read-only to `~/.codex/auth.json` when `~/.chicken/auth.json` does not exist yet
/// (never rotating Codex CLI's refresh token).
pub async fn load_credentials(http: &reqwest::Client) -> Result<AuthCredentials> {
    let path = auth_file_path();
    if path.exists() {
        let raw = fs::read_to_string(&path).context("failed reading ~/.chicken/auth.json")?;
        let mut stored: StoredAuth = serde_json::from_str(&raw)?;
        if stored.expires_at.is_none() {
            if let Ok((acct, exp, _)) = extract_jwt_claims(&stored.access_token) {
                stored.expires_at = exp;
                if stored.account_id.is_empty() {
                    stored.account_id = acct;
                }
            }
        }
        if is_expired_soon(stored.expires_at) {
            stored = refresh_chicken_auth_locked(http, &path).await?;
        }
        let (acct, _, plan) = extract_jwt_claims(&stored.access_token)?;
        let account_id = if stored.account_id.is_empty() {
            acct
        } else {
            stored.account_id
        };
        return Ok(AuthCredentials {
            access_token: stored.access_token,
            account_id,
            plan_type: plan,
        });
    }

    if let Some(codex) = read_codex_fallback() {
        if !is_expired_soon(codex.expires_at) {
            let (_, _, plan) = extract_jwt_claims(&codex.access_token)?;
            return Ok(AuthCredentials {
                access_token: codex.access_token,
                account_id: codex.account_id,
                plan_type: plan,
            });
        }
        bail!(
            "Your Codex sign-in (~/.codex/auth.json) has expired. Open Codex once to refresh it, or run `chicken login` (`--device` over SSH) to sign in to chicken directly. chicken never refreshes Codex's token, because that would sign Codex out."
        );
    }

    bail!("Not logged in. Run `chicken login` (or `chicken login --device` over SSH).")
}

async fn refresh_chicken_auth_locked(http: &reqwest::Client, path: &Path) -> Result<StoredAuth> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_path = path.with_extension("lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;

    // Acquire exclusive flock in blocking thread to prevent multi-terminal refresh races.
    let lock_file = tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            bail!("flock failed: {}", std::io::Error::last_os_error());
        }
        Ok(lock_file)
    })
    .await??;

    // Re-read after acquiring lock: another process may have already refreshed.
    let raw = fs::read_to_string(path)?;
    let current: StoredAuth = serde_json::from_str(&raw)?;
    if !is_expired_soon(current.expires_at) {
        drop(lock_file);
        return Ok(current);
    }

    let resp = http
        .post(format!("{AUTH_ISSUER}/oauth/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", current.refresh_token.as_str()),
            ("client_id", CLIENT_ID),
        ])
        .send()
        .await
        .context("OAuth token refresh request failed")?;

    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        drop(lock_file);
        bail!(
            "OAuth token refresh failed ({status}): {body}. Run `chicken login` to re-authenticate."
        );
    }

    let parsed: TokenResponse = serde_json::from_str(&body)?;
    let (access_account, expires_at, _) = extract_jwt_claims(&parsed.access_token)?;
    // Prefer the id_token's account claim (same order as autolith / codex-rs).
    let account_id = parsed
        .id_token
        .as_deref()
        .and_then(|t| extract_jwt_claims(t).ok())
        .map(|(a, _, _)| a)
        .filter(|a| !a.is_empty())
        .unwrap_or(access_account);
    let updated = StoredAuth {
        access_token: parsed.access_token,
        refresh_token: parsed.refresh_token.unwrap_or(current.refresh_token),
        id_token: parsed.id_token.or(current.id_token),
        account_id,
        expires_at,
        updated_at: Some(Utc::now()),
        borrowed_from_codex: false,
    };
    write_auth_atomic(path, &updated)?;
    drop(lock_file);
    Ok(updated)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

fn generate_pkce() -> (String, String, String) {
    let mut verifier_bytes = [0u8; 32];
    let mut state_bytes = [0u8; 16];
    let mut rng = rand::rng();
    rng.fill_bytes(&mut verifier_bytes);
    rng.fill_bytes(&mut state_bytes);
    let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = hex::encode(state_bytes);
    (verifier, challenge, state)
}

/// Interactive browser PKCE login on localhost:1455 (with manual paste fallback if port is busy).
pub async fn login_pkce(http: &reqwest::Client) -> Result<StoredAuth> {
    let (verifier, challenge, state) = generate_pkce();
    let mut auth_url = url::Url::parse(&format!("{AUTH_ISSUER}/oauth/authorize"))?;
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", OAUTH_SCOPE)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", ORIGINATOR)
        .append_pair("state", &state);

    let url_str = auth_url.to_string();
    let listener = TcpListener::bind("127.0.0.1:1455").await.ok();

    eprintln!("Open this URL to sign in with ChatGPT:\n\n  {url_str}\n");
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&url_str).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(&url_str).spawn();
    }

    let code = if let Some(listener) = listener {
        eprintln!("Waiting for callback on http://localhost:1455/auth/callback ...");
        wait_for_callback(listener, &state).await?
    } else {
        eprintln!(
            "Port 1455 is busy. After signing in, paste the full redirected localhost URL (or ?code=...) and press Enter:"
        );
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        extract_code_from_input(line.trim(), &state)?
    };

    exchange_code(http, &code, &verifier, REDIRECT_URI).await
}

async fn wait_for_callback(listener: TcpListener, expected_state: &str) -> Result<String> {
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(300), listener.accept())
        .await
        .context("timed out waiting for OAuth callback")??;

    let mut buf = [0u8; 4096];
    let n = socket.read(&mut buf).await?;
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let path_and_query = first_line.split_whitespace().nth(1).unwrap_or("");
    let full = format!("http://localhost:1455{path_and_query}");
    let res = extract_code_from_input(&full, expected_state);

    let html = match &res {
        Ok(_) => {
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html><body><h2>chicken signed in. You can close this tab.</h2></body></html>"
        }
        Err(e) => {
            let _ = e;
            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nOAuth state/code error."
        }
    };
    let _ = socket.write_all(html.as_bytes()).await;
    let _ = socket.shutdown().await;
    res
}

fn extract_code_from_input(input: &str, expected_state: &str) -> Result<String> {
    if let Ok(u) = url::Url::parse(input) {
        let mut code = None;
        let mut state = None;
        for (k, v) in u.query_pairs() {
            if k == "code" {
                code = Some(v.to_string());
            } else if k == "state" {
                state = Some(v.to_string());
            }
        }
        if let Some(st) = state {
            if st != expected_state {
                bail!("OAuth state mismatch");
            }
        }
        if let Some(c) = code {
            return Ok(c);
        }
    }
    if !input.is_empty() && !input.contains(' ') {
        return Ok(input.to_string());
    }
    bail!("could not extract authorization code from callback")
}

/// Headless SSH device-code flow (`chicken login --device`).
pub async fn login_device(http: &reqwest::Client) -> Result<StoredAuth> {
    let resp = http
        .post(format!("{AUTH_ISSUER}/api/accounts/deviceauth/usercode"))
        .json(&serde_json::json!({ "client_id": CLIENT_ID }))
        .send()
        .await
        .context("deviceauth usercode request failed")?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        bail!("deviceauth usercode failed ({status}): {body}");
    }
    let val: Value = serde_json::from_str(&body)?;
    let device_auth_id = val["device_auth_id"]
        .as_str()
        .ok_or_else(|| anyhow!("missing device_auth_id"))?
        .to_string();
    let user_code = val["user_code"]
        .as_str()
        .ok_or_else(|| anyhow!("missing user_code"))?
        .to_string();
    let interval = val["interval"].as_u64().unwrap_or(5).max(2);

    eprintln!(
        "\nSign in on any browser:\n  1. Open:  https://auth.openai.com/codex/device\n  2. Code:  {user_code}\n\nWaiting for approval..."
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(15 * 60);
    loop {
        if std::time::Instant::now() >= deadline {
            bail!("device sign-in timed out after 15 minutes; run `chicken login --device` again");
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let poll = http
            .post(format!("{AUTH_ISSUER}/api/accounts/deviceauth/token"))
            .json(&serde_json::json!({
                "device_auth_id": device_auth_id,
                "user_code": user_code
            }))
            .send()
            .await?;
        let st = poll.status().as_u16();
        if st == 403 || st == 404 {
            continue;
        }
        let text = poll.text().await?;
        if !(200..300).contains(&st) {
            bail!("deviceauth poll failed ({st}): {text}");
        }
        let tok: Value = serde_json::from_str(&text)?;
        let auth_code = tok["authorization_code"]
            .as_str()
            .ok_or_else(|| anyhow!("missing authorization_code"))?;
        let verifier = tok["code_verifier"]
            .as_str()
            .ok_or_else(|| anyhow!("missing code_verifier"))?;
        return exchange_code(http, auth_code, verifier, DEVICE_REDIRECT_URI).await;
    }
}

async fn exchange_code(
    http: &reqwest::Client,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<StoredAuth> {
    let resp = http
        .post(format!("{AUTH_ISSUER}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier),
        ])
        .send()
        .await
        .context("OAuth code exchange failed")?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        bail!("OAuth code exchange failed ({status}): {body}");
    }
    let parsed: TokenResponse = serde_json::from_str(&body)?;
    let (access_account, expires_at, _) = extract_jwt_claims(&parsed.access_token)?;
    // Prefer the id_token's account claim (same order as autolith / codex-rs).
    let account_id = parsed
        .id_token
        .as_deref()
        .and_then(|t| extract_jwt_claims(t).ok())
        .map(|(a, _, _)| a)
        .filter(|a| !a.is_empty())
        .unwrap_or(access_account);
    let stored = StoredAuth {
        access_token: parsed.access_token,
        refresh_token: parsed.refresh_token.unwrap_or_default(),
        id_token: parsed.id_token,
        account_id,
        expires_at,
        updated_at: Some(Utc::now()),
        borrowed_from_codex: false,
    };
    write_auth_atomic(&auth_file_path(), &stored)?;
    Ok(stored)
}
