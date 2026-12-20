use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info};
use url::Url;
use uuid::Uuid;

use crate::config::AccountConfig;
use crate::error::{CoreError, Result};
use crate::i18n::{t, tf};
use crate::secrets::{CredentialStore, SecretStorageKind};

pub const GRAPH_SCOPES: &str =
    "offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite Contacts.ReadWrite MailboxSettings.ReadWrite";

/// Shared HTTPS-capable `ureq::Agent` backed by `native-tls` (system CA store + connection pooling).
pub(crate) fn https_agent() -> Result<&'static ureq::Agent> {
    static AGENT: OnceLock<std::result::Result<ureq::Agent, String>> = OnceLock::new();
    let res = AGENT.get_or_init(|| {
        let connector = native_tls::TlsConnector::new()
            .map_err(|e| tf("mail.core.auth.tls_init_failed", &[("err", &e.to_string())]))?;
        Ok(ureq::AgentBuilder::new()
            .tls_connector(Arc::new(connector))
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(45))
            .timeout_write(Duration::from_secs(30))
            .user_agent("vexel-mail/0.1")
            .build())
    });
    res.as_ref().map_err(|e| CoreError::Backend(e.clone()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthTokenBundle {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_unix: i64,
}

impl OAuthTokenBundle {
    pub fn is_expiring_soon(&self, margin_secs: i64) -> bool {
        now_unix() + margin_secs >= self.expires_at_unix
    }
}

#[derive(Debug, Clone)]
pub struct DeviceCodePrompt {
    pub user_code: String,
    pub verification_uri: String,
    pub message: String,
    pub device_code: String,
    pub interval_secs: u64,
    pub expires_in_secs: u64,
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default = "default_expires_in")]
    expires_in: i64,
}

fn default_expires_in() -> i64 {
    3600
}

#[derive(Debug, Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    message: String,
    #[serde(default = "default_device_expires")]
    expires_in: u64,
    #[serde(default = "default_device_interval")]
    interval: u64,
}

fn default_device_expires() -> u64 {
    900
}

fn default_device_interval() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: String,
}

pub fn token_secret_key(account_id: &str) -> String {
    format!("oauth-{account_id}")
}

pub fn save_token_bundle(
    secrets: &CredentialStore,
    account_id: &str,
    bundle: &OAuthTokenBundle,
) -> Result<SecretStorageKind> {
    let json = serde_json::to_string(bundle)?;
    secrets.store_password(&token_secret_key(account_id), &json)
}

pub fn load_token_bundle(secrets: &CredentialStore, account_id: &str) -> Result<OAuthTokenBundle> {
    let raw = secrets.resolve_password(&token_secret_key(account_id), None)?;
    let bundle: OAuthTokenBundle = serde_json::from_str(&raw)?;
    Ok(bundle)
}

pub fn delete_token_bundle(secrets: &CredentialStore, account_id: &str) {
    secrets.delete_password(&token_secret_key(account_id));
}

pub fn generate_pkce() -> (String, String) {
    let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let challenge = pkce_s256_challenge(&verifier);
    (verifier, challenge)
}

pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Interactive OAuth2 Authorization Code + PKCE flow via ephemeral `http://localhost:<port>` loopback.
pub fn login_pkce_loopback<F>(
    tenant_id: &str,
    client_id: &str,
    stop: &AtomicBool,
    on_auth_url: F,
) -> Result<OAuthTokenBundle>
where
    F: FnOnce(&str),
{
    let tenant = normalize_tenant(tenant_id);
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| {
        CoreError::Backend(tf(
            "mail.core.auth.loopback_bind_failed",
            &[("err", &e.to_string())],
        ))
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|e| CoreError::Backend(format!("Loopback nonblocking failed: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| CoreError::Backend(format!("Loopback addr failed: {e}")))?
        .port();
    let redirect_uri = format!("http://localhost:{port}");

    let (verifier, challenge) = generate_pkce();
    let state = Uuid::new_v4().simple().to_string();

    let auth_url = Url::parse_with_params(
        &format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/authorize"),
        &[
            ("client_id", client_id.trim()),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri.as_str()),
            ("response_mode", "query"),
            ("scope", GRAPH_SCOPES),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state.as_str()),
            ("prompt", "select_account"),
        ],
    )
    .map_err(|e| {
        CoreError::Backend(tf(
            "mail.core.auth.invalid_oauth_url",
            &[("err", &e.to_string())],
        ))
    })?;

    on_auth_url(auth_url.as_str());

    let deadline = Instant::now() + Duration::from_secs(180);
    let code = loop {
        if stop.load(Ordering::Relaxed) {
            return Err(CoreError::Backend(t("mail.core.auth.login_cancelled")));
        }
        if Instant::now() >= deadline {
            return Err(CoreError::Backend(t("mail.core.auth.login_timeout")));
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                // Stray requests (favicon, prefetch, port scanners, a forged state) must not
                // abort the login: answer them and keep waiting for the real redirect.
                if !callback_matches_state(path, &state) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                match parse_oauth_callback(path, &state) {
                    Ok(code) => {
                        let html = format!(
                            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>VEXEL Mail</title><style>body{{font-family:Inter,system-ui,sans-serif;background:#303446;color:#c6d0f5;display:grid;place-items:center;height:100vh;margin:0}}.card{{background:#292c3c;border:1px solid #ca9ee6;border-radius:10px;padding:28px 34px;text-align:center}}h2{{color:#a6d189;margin:0 0 8px}}</style></head><body><div class=\"card\"><h2>{}</h2><p>{}</p></div></body></html>",
                            t("mail.core.auth.browser_connected_title"),
                            t("mail.core.auth.browser_connected_text"),
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        break code;
                    }
                    Err(err) => {
                        // The error text comes from the query string: escape it.
                        let msg = err
                            .to_string()
                            .replace('&', "&amp;")
                            .replace('<', "&lt;")
                            .replace('>', "&gt;")
                            .replace('"', "&quot;");
                        let html = format!(
                            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>VEXEL Mail</title></head><body style=\"font-family:sans-serif;background:#303446;color:#f28f91;padding:40px\"><h2>{title}</h2><p>{msg}</p></body></html>",
                            title = t("mail.core.auth.browser_failed_title"),
                        );
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        return Err(err);
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(120));
            }
            Err(err) => {
                return Err(CoreError::Backend(format!(
                    "Loopback accept failed: {e}",
                    e = err
                )));
            }
        }
    };

    exchange_auth_code(&tenant, client_id.trim(), &code, &redirect_uri, &verifier)
}

fn exchange_auth_code(
    tenant: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<OAuthTokenBundle> {
    let url = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token");
    let resp = https_agent()?.post(&url).send_form(&[
        ("client_id", client_id),
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
        ("scope", GRAPH_SCOPES),
    ]);
    parse_token_response(resp)
}

/// Starts an OAuth2 Device Code flow (ideal for logging in from a host browser while running in a VM).
pub fn start_device_code(tenant_id: &str, client_id: &str) -> Result<DeviceCodePrompt> {
    let tenant = normalize_tenant(tenant_id);
    let url = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/devicecode");
    let resp = https_agent()?
        .post(&url)
        .send_form(&[("client_id", client_id.trim()), ("scope", GRAPH_SCOPES)]);
    match resp {
        Ok(ok) => {
            let parsed: DeviceCodeResponse = ok.into_json().map_err(|e| {
                CoreError::Backend(tf(
                    "mail.core.auth.device_code_invalid_response",
                    &[("err", &e.to_string())],
                ))
            })?;
            Ok(DeviceCodePrompt {
                user_code: parsed.user_code,
                verification_uri: parsed.verification_uri,
                message: parsed.message,
                device_code: parsed.device_code,
                interval_secs: parsed.interval.max(2),
                expires_in_secs: parsed.expires_in.max(60),
            })
        }
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            Err(CoreError::Backend(format_oauth_error(
                &t("mail.core.auth.device_code_failed"),
                code,
                &body,
            )))
        }
        Err(err) => Err(CoreError::Backend(tf(
            "mail.core.auth.device_code_network_error",
            &[("err", &err.to_string())],
        ))),
    }
}

/// Polls Microsoft Entra ID until the user finishes the Device Code login or the prompt expires.
pub fn poll_device_code(
    tenant_id: &str,
    client_id: &str,
    prompt: &DeviceCodePrompt,
    stop: &AtomicBool,
) -> Result<OAuthTokenBundle> {
    let tenant = normalize_tenant(tenant_id);
    let url = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token");
    let deadline = Instant::now() + Duration::from_secs(prompt.expires_in_secs.min(600));
    let mut interval = Duration::from_secs(prompt.interval_secs.max(3));

    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return Err(CoreError::Backend(t(
                "mail.core.auth.device_code_cancelled",
            )));
        }
        sleep_interruptible(stop, interval);
        if stop.load(Ordering::Relaxed) {
            return Err(CoreError::Backend(t(
                "mail.core.auth.device_code_cancelled",
            )));
        }

        let resp = https_agent()?.post(&url).send_form(&[
            ("client_id", client_id.trim()),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", prompt.device_code.as_str()),
        ]);

        match resp {
            Ok(ok) => return parse_token_response(Ok(ok)),
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                if let Ok(err_obj) = serde_json::from_str::<OAuthErrorBody>(&body) {
                    match err_obj.error.as_str() {
                        "authorization_pending" => continue,
                        "slow_down" => {
                            // RFC 8628 §3.5: increase the polling interval by 5 seconds.
                            interval += Duration::from_secs(5);
                            continue;
                        }
                        "expired_token" => {
                            return Err(CoreError::Backend(t(
                                "mail.core.auth.device_code_expired",
                            )));
                        }
                        "access_denied" => {
                            return Err(CoreError::Backend(t("mail.core.auth.login_denied")));
                        }
                        _ => {}
                    }
                }
                return Err(CoreError::Backend(format_oauth_error(
                    &t("mail.core.auth.token_fetch_failed"),
                    code,
                    &body,
                )));
            }
            Err(err) => {
                return Err(CoreError::Backend(tf(
                    "mail.core.auth.network_error",
                    &[("err", &err.to_string())],
                )));
            }
        }
    }

    Err(CoreError::Backend(t("mail.core.auth.device_code_timeout")))
}

/// Ensures a valid, non-expired access token for an Exchange 365 account, transparently
/// refreshing & persisting rotated tokens via `refresh_token`.
pub fn ensure_valid_access_token(cfg: &AccountConfig, secrets: &CredentialStore) -> Result<String> {
    let bundle = load_token_bundle(secrets, &cfg.id)?;
    if !bundle.is_expiring_soon(120) {
        return Ok(bundle.access_token);
    }

    let refresh_tok = bundle.refresh_token.as_deref().ok_or_else(|| {
        CoreError::Backend(tf("mail.core.auth.token_expired", &[("email", &cfg.email)]))
    })?;

    let client_id = cfg
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CoreError::Backend(tf("mail.core.auth.no_client_id", &[("account", &cfg.id)]))
        })?;
    let tenant = normalize_tenant(cfg.effective_tenant_id());

    debug!(account = %cfg.id, "refreshing Microsoft Graph OAuth2 token");
    let url = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token");
    // Omit `scope` on refresh so existing tokens granted before Calendar/Contacts scopes keep refreshing seamlessly.
    let resp = https_agent()?.post(&url).send_form(&[
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_tok),
    ]);
    let mut refreshed = parse_token_response(resp)?;
    if refreshed.refresh_token.is_none() {
        refreshed.refresh_token = Some(refresh_tok.to_string());
    }
    let _ = save_token_bundle(secrets, &cfg.id, &refreshed);
    info!(account = %cfg.id, "refreshed Microsoft Graph access token");
    Ok(refreshed.access_token)
}

fn parse_token_response(
    resp: std::result::Result<ureq::Response, ureq::Error>,
) -> Result<OAuthTokenBundle> {
    match resp {
        Ok(ok) => {
            let tok: TokenEndpointResponse = ok.into_json().map_err(|e| {
                CoreError::Backend(tf(
                    "mail.core.auth.token_invalid_response",
                    &[("err", &e.to_string())],
                ))
            })?;
            Ok(OAuthTokenBundle {
                access_token: tok.access_token,
                refresh_token: tok.refresh_token,
                expires_at_unix: now_unix() + tok.expires_in.max(60),
            })
        }
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            Err(CoreError::Backend(format_oauth_error(
                &t("mail.core.auth.token_error"),
                code,
                &body,
            )))
        }
        Err(err) => Err(CoreError::Backend(tf(
            "mail.core.auth.network_error",
            &[("err", &err.to_string())],
        ))),
    }
}

/// Whether a loopback request carries our OAuth `state` (i.e. is the real redirect).
fn callback_matches_state(request_target: &str, expected_state: &str) -> bool {
    Url::parse(&format!("http://localhost{request_target}")).is_ok_and(|u| {
        u.query_pairs()
            .any(|(k, v)| k == "state" && v == expected_state)
    })
}

pub fn parse_oauth_callback(request_target: &str, expected_state: &str) -> Result<String> {
    let full = format!("http://localhost{request_target}");
    let parsed = Url::parse(&full).map_err(|e| {
        CoreError::Backend(tf(
            "mail.core.auth.invalid_callback_url",
            &[("err", &e.to_string())],
        ))
    })?;
    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut err_name: Option<String> = None;
    let mut err_desc: Option<String> = None;

    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => err_name = Some(v.into_owned()),
            "error_description" => err_desc = Some(v.into_owned()),
            _ => {}
        }
    }

    if let Some(err) = err_name {
        let desc = err_desc.unwrap_or_default();
        return Err(CoreError::Backend(tf(
            "mail.core.auth.microsoft_error",
            &[("code", &err), ("desc", &desc)],
        )));
    }
    if state.as_deref() != Some(expected_state) {
        return Err(CoreError::Backend(t("mail.core.auth.state_mismatch")));
    }
    code.filter(|c| !c.is_empty())
        .ok_or_else(|| CoreError::Backend(t("mail.core.auth.no_auth_code")))
}

fn format_oauth_error(prefix: &str, status: u16, body: &str) -> String {
    if let Ok(obj) = serde_json::from_str::<OAuthErrorBody>(body) {
        if !obj.error_description.is_empty() {
            let first_line = obj
                .error_description
                .lines()
                .next()
                .unwrap_or(&obj.error_description);
            return format!("{prefix} ({}): {first_line}", obj.error);
        }
        if !obj.error.is_empty() {
            return format!("{prefix} (HTTP {status}: {})", obj.error);
        }
    }
    format!("{prefix} (HTTP {status})")
}

fn normalize_tenant(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        "common".into()
    } else {
        t.to_string()
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sleep_interruptible(stop: &AtomicBool, dur: Duration) {
    let steps = (dur.as_millis() / 200).max(1);
    for _ in 0..steps {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256_challenge(verifier), expected);
    }

    #[test]
    fn https_agent_initializes_with_native_tls() {
        assert!(https_agent().is_ok());
    }

    #[test]
    fn parses_valid_and_error_oauth_callbacks() {
        assert!(callback_matches_state("/?code=abc123&state=xyz", "xyz"));
        assert!(!callback_matches_state("/favicon.ico", "xyz"));
        assert!(!callback_matches_state("/?code=evil&state=nope", "xyz"));
        let code = parse_oauth_callback("/?code=abc123&state=xyz", "xyz").unwrap();
        assert_eq!(code, "abc123");

        assert!(parse_oauth_callback("/?code=abc123&state=wrong", "xyz").is_err());
        assert!(
            parse_oauth_callback("/?error=access_denied&error_description=Cancelled", "xyz")
                .is_err()
        );
    }
}
