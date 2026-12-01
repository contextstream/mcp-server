//! Device flow authentication for ContextStream.
//!
//! Implements OAuth 2.0 Device Authorization Grant (RFC 8628).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Device login response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceLoginResponse {
    /// Device code for polling.
    pub device_code: String,

    /// User code to display.
    pub user_code: String,

    /// Verification URL for user.
    pub verification_uri: String,

    /// Polling interval in seconds.
    #[serde(default = "default_interval")]
    pub interval: u64,

    /// Expiration time in seconds.
    #[serde(default = "default_expires_in")]
    pub expires_in: u64,
}

fn default_interval() -> u64 {
    5
}

fn default_expires_in() -> u64 {
    600
}

/// Token response from device flow completion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenResponse {
    /// Access token (JWT).
    pub access_token: String,

    /// Token type (usually "Bearer").
    pub token_type: String,

    /// Expiration time in seconds.
    #[serde(default)]
    pub expires_in: Option<u64>,

    /// Refresh token (if provided).
    #[serde(default)]
    pub refresh_token: Option<String>,
}

/// Device flow polling error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceFlowError {
    pub error: String,
    pub error_description: Option<String>,
}

/// Get the base API URL.
fn api_url() -> String {
    std::env::var("CONTEXTSTREAM_API_URL")
        .unwrap_or_else(|_| "https://api.contextstream.io".to_string())
}

/// MachineStream starts the same device grant as other clients. Only its browser
/// approval page changes, and only for the hosted API that issued the code.
fn device_approval_url(api: &str, portal: Option<&str>, response: &DeviceLoginResponse) -> String {
    if api.trim_end_matches('/') == "https://api.contextstream.io"
        && portal == Some("machinestream")
    {
        format!(
            "https://console.machinestream.io/device?user_code={}",
            urlencoding::encode(&response.user_code)
        )
    } else {
        response.verification_uri.clone()
    }
}

/// Start device login flow.
pub async fn start_device_login() -> Result<DeviceLoginResponse> {
    let client = crate::http::client();
    let api = api_url();
    let url = format!("{api}/api/v1/auth/device/start");

    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "client_id": "contextstream-cli",
            "scope": "openid profile email"
        }))
        .send()
        .await?;

    if !response.status().is_success() {
        let error_text = response.text().await?;
        return Err(anyhow::anyhow!(
            "Failed to start device login: {}",
            error_text
        ));
    }

    let mut device_response: DeviceLoginResponse = response.json().await?;
    device_response.verification_uri = device_approval_url(
        &api,
        std::env::var("CONTEXTSTREAM_DEVICE_PORTAL").ok().as_deref(),
        &device_response,
    );
    Ok(device_response)
}

/// Poll for device login completion.
pub async fn poll_device_login(device_code: &str, interval: u64) -> Result<TokenResponse> {
    let client = crate::http::client();
    let url = format!("{}/api/v1/auth/device/token", api_url());
    let mut poll_interval = Duration::from_secs(interval);

    loop {
        tokio::time::sleep(poll_interval).await;

        let response = client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({
                "device_code": device_code,
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            return Err(anyhow::anyhow!("Device login poll failed: {}", error_text));
        }

        // The API returns 200 for both pending and authorized states.
        // Parse as generic JSON first, then check the status field.
        let body: serde_json::Value = response.json().await?;

        let status = body.get("status").and_then(|s| s.as_str()).unwrap_or("");

        match status {
            "authorized" => {
                let access_token = body
                    .get("access_token")
                    .and_then(|t| t.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing access_token in authorized response"))?
                    .to_string();

                return Ok(TokenResponse {
                    access_token,
                    token_type: "Bearer".to_string(),
                    expires_in: body.get("expires_in").and_then(|v| v.as_u64()),
                    refresh_token: body
                        .get("refresh_token")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                });
            }
            "pending" => {
                // Update interval if provided
                if let Some(new_interval) = body.get("interval").and_then(|v| v.as_u64()) {
                    poll_interval = Duration::from_secs(new_interval);
                }
                continue;
            }
            "expired" => {
                return Err(anyhow::anyhow!("Device code expired. Please try again."));
            }
            "denied" => {
                return Err(anyhow::anyhow!("Access denied by user."));
            }
            _ => {
                return Err(anyhow::anyhow!(
                    "Unexpected device login status: {}",
                    status
                ));
            }
        }
    }
}

/// Outcome of a single device-login poll (no sleeping, no looping), for
/// callers that are themselves polled by a host (MCP tool calls).
#[derive(Debug, Clone)]
pub enum DevicePollOutcome {
    Pending { interval: u64 },
    Authorized(TokenResponse),
    Expired,
    Denied,
}

/// Poll the device-login endpoint exactly once.
pub async fn poll_device_login_once(device_code: &str) -> Result<DevicePollOutcome> {
    let client = crate::http::client_builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let url = format!("{}/api/v1/auth/device/token", api_url());

    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "device_code": device_code }))
        .send()
        .await?;

    let status_code = response.status();
    if status_code.as_u16() == 404 || status_code.as_u16() == 410 {
        return Ok(DevicePollOutcome::Expired);
    }
    if !status_code.is_success() {
        let error_text = response.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("Device login poll failed: {}", error_text));
    }

    let body: serde_json::Value = response.json().await?;
    let status = body.get("status").and_then(|s| s.as_str()).unwrap_or("");
    match status {
        "authorized" => {
            let access_token = body
                .get("access_token")
                .and_then(|t| t.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing access_token in authorized response"))?
                .to_string();
            Ok(DevicePollOutcome::Authorized(TokenResponse {
                access_token,
                token_type: "Bearer".to_string(),
                expires_in: body.get("expires_in").and_then(|v| v.as_u64()),
                refresh_token: body
                    .get("refresh_token")
                    .and_then(|v| v.as_str())
                    .map(String::from),
            }))
        }
        "pending" => Ok(DevicePollOutcome::Pending {
            interval: body
                .get("interval")
                .and_then(|v| v.as_u64())
                .unwrap_or_else(default_interval),
        }),
        "expired" => Ok(DevicePollOutcome::Expired),
        "denied" => Ok(DevicePollOutcome::Denied),
        other => Err(anyhow::anyhow!("Unexpected device login status: {}", other)),
    }
}

// ---------------------------------------------------------------------------
// Inline email + SMS signup (server family: /api/v1/auth/mcp-signup/*)
// ---------------------------------------------------------------------------

/// Public signup requirements published by the server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignupConfig {
    #[serde(default)]
    pub phone_required: bool,
    #[serde(default)]
    pub inline_signup_available: bool,
    #[serde(default)]
    pub sms_consent_text: String,
    #[serde(default)]
    pub consent_version: String,
    #[serde(default)]
    pub email_first_passwordless: bool,
}

/// Error surfaced by the signup endpoints, with the server's error code so
/// callers can branch (account_exists, verification_locked, ...).
#[derive(Debug, Clone)]
pub struct SignupApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for SignupApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for SignupApiError {}

#[derive(Debug, Clone, Deserialize)]
pub struct SignupStartResponse {
    pub attempt_id: String,
    pub client_secret: String,
    pub email: String,
    #[serde(default)]
    pub email_code_expires_in: i64,
    #[serde(default)]
    pub resend_after: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignupStepResponse {
    pub status: String,
    #[serde(default)]
    pub next: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignupConsentResponse {
    pub status: String,
    pub phone_last4: String,
    #[serde(default)]
    pub line_type: String,
    #[serde(default)]
    pub country_code: Option<String>,
    pub consent_text: String,
    pub consent_version: String,
    pub consent_token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignupSmsSentResponse {
    pub status: String,
    pub phone_last4: String,
    #[serde(default)]
    pub code_expires_in: Option<i64>,
    #[serde(default)]
    pub resend_after: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignupResendResponse {
    pub status: String,
    #[serde(default)]
    pub code_expires_in: Option<i64>,
    #[serde(default)]
    pub resend_after: i64,
    #[serde(default)]
    pub sends_remaining: i16,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignupApiKey {
    pub id: String,
    pub secret: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignupCompleteResponse {
    pub status: String,
    pub user_id: String,
    pub email: String,
    pub api_key: SignupApiKey,
    pub api_url: String,
    #[serde(default)]
    pub dashboard_url: String,
}

fn signup_client() -> Result<reqwest::Client> {
    Ok(crate::http::client_builder()
        .timeout(Duration::from_secs(25))
        .build()?)
}

async fn signup_post<T: for<'de> Deserialize<'de>>(
    path: &str,
    body: serde_json::Value,
) -> Result<T> {
    let url = format!("{}/api/v1/auth/mcp-signup/{}", api_url(), path);
    let response = signup_client()?
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        return Err(SignupApiError {
            status,
            code: parsed
                .get("code")
                .and_then(|c| c.as_str())
                .unwrap_or("error")
                .to_string(),
            message: parsed
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or(if text.is_empty() {
                    "request failed"
                } else {
                    text.as_str()
                })
                .to_string(),
        }
        .into());
    }
    Ok(serde_json::from_str(&text)?)
}

/// `GET /api/v1/auth/signup-config`.
pub async fn fetch_signup_config() -> Result<SignupConfig> {
    let url = format!("{}/api/v1/auth/signup-config", api_url());
    let response = signup_client()?.get(&url).send().await?;
    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "signup-config request failed: {}",
            response.status()
        ));
    }
    Ok(response.json().await?)
}

pub async fn start_email_signup(
    email: &str,
    full_name: Option<&str>,
    client: serde_json::Value,
) -> Result<SignupStartResponse> {
    signup_post(
        "start",
        serde_json::json!({
            "email": email,
            "full_name": full_name,
            "signup_source": "mcp_inline",
            "client": client,
        }),
    )
    .await
}

pub async fn verify_signup_email(
    attempt_id: &str,
    client_secret: &str,
    code: &str,
) -> Result<SignupStepResponse> {
    signup_post(
        "verify-email",
        serde_json::json!({ "attempt_id": attempt_id, "client_secret": client_secret, "code": code }),
    )
    .await
}

pub async fn resend_signup_email(
    attempt_id: &str,
    client_secret: &str,
) -> Result<SignupResendResponse> {
    signup_post(
        "resend-email",
        serde_json::json!({ "attempt_id": attempt_id, "client_secret": client_secret }),
    )
    .await
}

pub async fn request_sms_consent(
    attempt_id: &str,
    client_secret: &str,
    phone: &str,
) -> Result<SignupConsentResponse> {
    signup_post(
        "request-sms-consent",
        serde_json::json!({ "attempt_id": attempt_id, "client_secret": client_secret, "phone": phone }),
    )
    .await
}

pub async fn add_signup_phone(
    attempt_id: &str,
    client_secret: &str,
    consent_token: &str,
    surface: &str,
    user_response: Option<&str>,
) -> Result<SignupSmsSentResponse> {
    signup_post(
        "add-phone",
        serde_json::json!({
            "attempt_id": attempt_id,
            "client_secret": client_secret,
            "consent_token": consent_token,
            "surface": surface,
            "user_response": user_response,
        }),
    )
    .await
}

pub async fn resend_signup_sms(
    attempt_id: &str,
    client_secret: &str,
) -> Result<SignupResendResponse> {
    signup_post(
        "resend-sms",
        serde_json::json!({ "attempt_id": attempt_id, "client_secret": client_secret }),
    )
    .await
}

pub async fn verify_signup_phone(
    attempt_id: &str,
    client_secret: &str,
    code: &str,
) -> Result<SignupCompleteResponse> {
    signup_post(
        "verify-phone",
        serde_json::json!({ "attempt_id": attempt_id, "client_secret": client_secret, "code": code }),
    )
    .await
}

pub async fn fetch_signup_credentials(
    attempt_id: &str,
    client_secret: &str,
) -> Result<SignupCompleteResponse> {
    signup_post(
        "credentials",
        serde_json::json!({ "attempt_id": attempt_id, "client_secret": client_secret }),
    )
    .await
}

pub async fn ack_signup_credentials(
    attempt_id: &str,
    client_secret: &str,
) -> Result<SignupStepResponse> {
    signup_post(
        "ack",
        serde_json::json!({ "attempt_id": attempt_id, "client_secret": client_secret }),
    )
    .await
}

pub async fn cancel_signup(attempt_id: &str, client_secret: &str) -> Result<SignupStepResponse> {
    signup_post(
        "cancel",
        serde_json::json!({ "attempt_id": attempt_id, "client_secret": client_secret }),
    )
    .await
}

// ---------------------------------------------------------------------------
// MCP guest trial (server family: /api/v1/auth/guest/mcp/*, /auth/guest/handoff)
// ---------------------------------------------------------------------------

/// The API base this process talks to (`CONTEXTSTREAM_API_URL`, else the
/// hosted API), without a trailing slash.
pub fn api_base() -> String {
    api_url().trim_end_matches('/').to_string()
}

/// Error codes the guest endpoints send, so callers can branch on them.
pub const GUEST_ERROR_CODES: [&str; 8] = [
    "mcp_guest_disabled",
    "guest_challenge_invalid",
    "guest_challenge_expired",
    "guest_challenge_used",
    "guest_limit",
    "guest_trial_used",
    "already_account",
    "handoff_expired",
];

/// The code callers see when the server has no guest endpoints at all (an API
/// older than the MCP guest trial answers 404 without a code).
pub const GUEST_UNAVAILABLE_CODE: &str = "guest_unavailable";

/// The highest proof-of-work difficulty this client will attempt. The server
/// clamps to 16..=26; anything above this is refused rather than burning CPU.
pub const GUEST_POW_MAX_BITS: u32 = 30;

/// A refusal from a guest endpoint. `message` is the server's text and is
/// never shown verbatim to users: callers branch on `code`.
#[derive(Debug, Clone)]
pub struct GuestApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for GuestApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "guest request refused (HTTP {}, {})",
            self.status, self.code
        )
    }
}

impl std::error::Error for GuestApiError {}

/// `POST /auth/guest/mcp/challenge`.
#[derive(Debug, Clone, Deserialize)]
pub struct GuestChallenge {
    pub challenge: String,
    #[serde(default = "default_guest_difficulty")]
    pub difficulty: u32,
    #[serde(default)]
    pub algorithm: String,
    #[serde(default)]
    pub expires_in: u64,
}

fn default_guest_difficulty() -> u32 {
    20
}

/// What `trial` says about the allowance. Every number comes from the server.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuestTrialInfo {
    #[serde(default)]
    pub allowance: Option<i64>,
    #[serde(default)]
    pub renews: Option<bool>,
    #[serde(default)]
    pub max_projects: Option<i64>,
    #[serde(default)]
    pub free_monthly_credits: Option<i64>,
}

/// `POST /auth/guest/mcp/start`. Holds secrets: no `Debug` that prints them.
#[derive(Clone, Deserialize)]
pub struct GuestStartResponse {
    pub api_key: String,
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub user: serde_json::Value,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub trial: GuestTrialInfo,
}

impl GuestStartResponse {
    /// The guest's user id, from `user.id`.
    pub fn user_id(&self) -> Option<String> {
        self.user
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }
}

impl std::fmt::Debug for GuestStartResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestStartResponse")
            .field("api_key", &"[redacted]")
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .field("expires_in", &self.expires_in)
            .field("workspace_id", &self.workspace_id)
            .field("trial", &self.trial)
            .finish()
    }
}

/// What a guest start sends besides the proof.
#[derive(Debug, Clone, Serialize)]
pub struct GuestStartParams {
    pub installation_id: String,
    /// `mcp_installer` (setup) or `mcp_tool` (the account tool).
    pub source: String,
    /// `{ os, arch, mcp_version, editor? }`; never secrets or the hostname.
    pub client: serde_json::Value,
}

/// `POST /auth/guest/handoff`. The URL carries a one-time secret in its
/// fragment: it is shown to the person, never logged.
#[derive(Clone, Deserialize)]
pub struct GuestHandoff {
    pub url: String,
    #[serde(default = "default_handoff_expires_in")]
    pub expires_in: u64,
}

fn default_handoff_expires_in() -> u64 {
    900
}

impl std::fmt::Debug for GuestHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestHandoff")
            .field("url", &"[redacted]")
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// `POST /auth/refresh`.
#[derive(Clone, Deserialize)]
pub struct RefreshedTokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
}

impl std::fmt::Debug for RefreshedTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshedTokens")
            .field("access_token", &"[redacted]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[redacted]"),
            )
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// The stable code in an error body: the first known guest code found in
/// `code`, `error.code`, `error.details.code|reason`, `details.code|reason`
/// or `reason`, then in the message text; else the first code-like string;
/// else `fallback`.
pub fn guest_error_code(body: &serde_json::Value, fallback: &str) -> String {
    let candidates: Vec<&str> = [
        body.get("code"),
        body.pointer("/error/code"),
        body.pointer("/error/details/code"),
        body.pointer("/error/details/reason"),
        body.pointer("/details/code"),
        body.pointer("/details/reason"),
        body.get("reason"),
        body.get("error").filter(|value| value.is_string()),
    ]
    .into_iter()
    .flatten()
    .filter_map(serde_json::Value::as_str)
    .collect();
    if let Some(known) = candidates
        .iter()
        .find(|code| GUEST_ERROR_CODES.contains(code))
    {
        return (*known).to_string();
    }
    let messages: Vec<&str> = [body.get("message"), body.pointer("/error/message")]
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    for code in GUEST_ERROR_CODES {
        if messages.iter().any(|message| message.contains(code)) {
            return code.to_string();
        }
    }
    candidates
        .first()
        .map(|code| code.to_string())
        .unwrap_or_else(|| fallback.to_string())
}

/// Unwrap `{ "success": true, "data": {...} }` when the API sends it.
fn unwrap_success_envelope(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(mut object)
            if object.contains_key("success")
                && object.get("data").is_some_and(serde_json::Value::is_object) =>
        {
            object.remove("data").unwrap_or_default()
        }
        other => other,
    }
}

fn guest_http_client() -> Result<reqwest::Client> {
    Ok(crate::http::client_builder()
        .timeout(Duration::from_secs(20))
        .build()?)
}

async fn guest_post<T: for<'de> Deserialize<'de>>(
    api: &str,
    path: &str,
    bearer: Option<&str>,
    body: serde_json::Value,
) -> Result<T> {
    let url = format!("{}/api/v1/auth/{}", api.trim_end_matches('/'), path);
    let mut request = guest_http_client()?
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&body);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request.send().await?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let fallback = if status == 404 {
            GUEST_UNAVAILABLE_CODE
        } else {
            "error"
        };
        let code = guest_error_code(&parsed, fallback);
        // A 404 without a guest code is an API that predates the endpoint.
        let code = if status == 404 && !GUEST_ERROR_CODES.contains(&code.as_str()) {
            GUEST_UNAVAILABLE_CODE.to_string()
        } else {
            code
        };
        let message = [parsed.pointer("/error/message"), parsed.get("message")]
            .into_iter()
            .flatten()
            .find_map(serde_json::Value::as_str)
            .unwrap_or("request failed")
            .to_string();
        return Err(GuestApiError {
            status,
            code,
            message,
        }
        .into());
    }
    let value: serde_json::Value = serde_json::from_str(&text)?;
    Ok(serde_json::from_value(unwrap_success_envelope(value))?)
}

/// `POST /api/v1/auth/guest/mcp/challenge`.
pub async fn fetch_guest_challenge(api: &str) -> Result<GuestChallenge> {
    guest_post(api, "guest/mcp/challenge", None, serde_json::json!({})).await
}

/// Number of leading zero bits in `digest`.
pub fn leading_zero_bits(digest: &[u8]) -> u32 {
    let mut bits = 0;
    for byte in digest {
        if *byte == 0 {
            bits += 8;
        } else {
            bits += byte.leading_zeros();
            break;
        }
    }
    bits
}

/// Whether `sha256(challenge + ":" + solution)` has at least `bits` leading
/// zero bits: the check the server makes.
pub fn verify_guest_solution(challenge: &str, solution: u64, bits: u32) -> bool {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{challenge}:{solution}").as_bytes());
    leading_zero_bits(&digest) >= bits
}

/// Decimal digits of `value` into `buffer`, returning the used tail.
fn decimal(value: u64, buffer: &mut [u8; 20]) -> &[u8] {
    let mut index = buffer.len();
    let mut rest = value;
    loop {
        index -= 1;
        buffer[index] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    &buffer[index..]
}

/// Solve a guest proof-of-work: the smallest-effort `solution` such that
/// `sha256(challenge + ":" + solution)` has `bits` leading zero bits. Runs on
/// every available core (thread `i` tries `i, i + n, i + 2n, ...`), stops as
/// soon as one thread finds an answer, when `cancel` is set, or at
/// `deadline`. At 20 bits this takes well under a second on a laptop.
pub fn solve_guest_challenge(
    challenge: &str,
    bits: u32,
    cancel: &std::sync::atomic::AtomicBool,
    deadline: Option<std::time::Instant>,
) -> Option<u64> {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};

    if bits > GUEST_POW_MAX_BITS {
        return None;
    }
    let threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, 64) as u64;
    let mut prefix = Sha256::new();
    prefix.update(challenge.as_bytes());
    prefix.update(b":");
    let found = AtomicU64::new(u64::MAX);
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for start in 0..threads {
            let prefix = prefix.clone();
            let found = &found;
            let stop = &stop;
            scope.spawn(move || {
                let mut buffer = [0u8; 20];
                let mut candidate = start;
                let mut checked: u32 = 0;
                loop {
                    let mut hasher = prefix.clone();
                    hasher.update(decimal(candidate, &mut buffer));
                    if leading_zero_bits(&hasher.finalize()) >= bits {
                        found.fetch_min(candidate, Ordering::SeqCst);
                        stop.store(true, Ordering::SeqCst);
                        return;
                    }
                    checked = checked.wrapping_add(1);
                    if checked.is_multiple_of(4096)
                        && (stop.load(Ordering::Relaxed)
                            || cancel.load(Ordering::Relaxed)
                            || deadline.is_some_and(|at| std::time::Instant::now() >= at))
                    {
                        stop.store(true, Ordering::SeqCst);
                        return;
                    }
                    candidate = match candidate.checked_add(threads) {
                        Some(next) => next,
                        None => return,
                    };
                }
            });
        }
    });
    match found.load(Ordering::SeqCst) {
        u64::MAX => None,
        solution => Some(solution),
    }
}

/// [`solve_guest_challenge`] off the async runtime, giving up after
/// `timeout` (the work stops when the future is dropped, too).
pub async fn solve_guest_challenge_async(
    challenge: String,
    bits: u32,
    timeout: Duration,
) -> Option<u64> {
    struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _guard = CancelOnDrop(cancel.clone());
    let deadline = std::time::Instant::now() + timeout;
    tokio::task::spawn_blocking(move || {
        solve_guest_challenge(&challenge, bits, &cancel, Some(deadline))
    })
    .await
    .ok()
    .flatten()
}

/// `POST /api/v1/auth/guest/mcp/start` with a solved challenge.
pub async fn start_mcp_guest(
    api: &str,
    challenge: &str,
    solution: u64,
    params: &GuestStartParams,
) -> Result<GuestStartResponse> {
    guest_post(
        api,
        "guest/mcp/start",
        None,
        serde_json::json!({
            "challenge": challenge,
            "solution": solution.to_string(),
            "installation_id": params.installation_id,
            "client": params.client,
            "source": params.source,
        }),
    )
    .await
}

/// How long a guest start may spend on the proof-of-work.
pub const GUEST_POW_TIMEOUT: Duration = Duration::from_secs(20);

/// Challenge, solve, start. A challenge that expired or was already used
/// while solving is retried once with a fresh one.
pub async fn start_guest_trial(api: &str, params: &GuestStartParams) -> Result<GuestStartResponse> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let challenge = fetch_guest_challenge(api).await?;
        let solution = solve_guest_challenge_async(
            challenge.challenge.clone(),
            challenge.difficulty,
            GUEST_POW_TIMEOUT,
        )
        .await
        .ok_or_else(|| GuestApiError {
            status: 0,
            code: "guest_challenge_unsolved".to_string(),
            message: "the proof of work did not finish in time".to_string(),
        })?;
        match start_mcp_guest(api, &challenge.challenge, solution, params).await {
            Err(error)
                if attempt < 2
                    && error.downcast_ref::<GuestApiError>().is_some_and(|api| {
                        matches!(
                            api.code.as_str(),
                            "guest_challenge_expired" | "guest_challenge_used"
                        )
                    }) =>
            {
                continue;
            }
            other => return other,
        }
    }
}

/// `POST /api/v1/auth/guest/handoff` with the guest's JWT (API keys are
/// refused by the server). `intent` is `free` or `pro`.
pub async fn create_guest_handoff(
    api: &str,
    access_token: &str,
    intent: &str,
) -> Result<GuestHandoff> {
    guest_post(
        api,
        "guest/handoff",
        Some(access_token),
        serde_json::json!({ "intent": intent, "client": "mcp" }),
    )
    .await
}

/// `POST /api/v1/auth/refresh`: fresh session tokens for a refresh token.
pub async fn refresh_access_token(api: &str, refresh_token: &str) -> Result<RefreshedTokens> {
    guest_post(
        api,
        "refresh",
        None,
        serde_json::json!({ "refresh_token": refresh_token }),
    )
    .await
}

#[cfg(test)]
mod guest_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn leading_zero_bits_counts_across_bytes() {
        assert_eq!(leading_zero_bits(&[0xff]), 0);
        assert_eq!(leading_zero_bits(&[0x80]), 0);
        assert_eq!(leading_zero_bits(&[0x40]), 1);
        assert_eq!(leading_zero_bits(&[0x00, 0x0f]), 12);
        assert_eq!(leading_zero_bits(&[0x00, 0x00, 0x01]), 23);
        assert_eq!(leading_zero_bits(&[0x00, 0x00]), 16);
    }

    #[test]
    fn decimal_matches_to_string() {
        let mut buffer = [0u8; 20];
        for value in [0u64, 7, 10, 12345, u64::MAX] {
            assert_eq!(
                decimal(value, &mut buffer),
                value.to_string().as_bytes(),
                "{value}"
            );
        }
    }

    #[test]
    fn solver_finds_a_solution_the_server_check_accepts() {
        let cancel = AtomicBool::new(false);
        for bits in [0, 8, 12, 14] {
            let challenge = format!("payload.signature-{bits}");
            let solution =
                solve_guest_challenge(&challenge, bits, &cancel, None).expect("a solution exists");
            assert!(verify_guest_solution(&challenge, solution, bits), "{bits}");
        }
    }

    #[test]
    fn verify_rejects_too_few_bits_and_other_challenges() {
        let cancel = AtomicBool::new(false);
        let challenge = "abc.def";
        let solution = solve_guest_challenge(challenge, 12, &cancel, None).unwrap();
        // Find the exact strength of this solution: it never satisfies one
        // bit more than it has.
        use sha2::{Digest, Sha256};
        let strength = leading_zero_bits(&Sha256::digest(
            format!("{challenge}:{solution}").as_bytes(),
        ));
        assert!(strength >= 12);
        assert!(!verify_guest_solution(challenge, solution, strength + 1));
        // The proof is bound to its challenge: the same solution does not
        // carry over to a tampered one (deterministic for these inputs).
        assert!(!verify_guest_solution("abc.deX", solution, 12));
    }

    #[test]
    fn solver_honours_cancel_deadline_and_absurd_difficulty() {
        let cancel = AtomicBool::new(true);
        assert_eq!(solve_guest_challenge("x", 28, &cancel, None), None);
        let live = AtomicBool::new(false);
        let past = std::time::Instant::now();
        assert_eq!(solve_guest_challenge("x", 28, &live, Some(past)), None);
        assert_eq!(
            solve_guest_challenge("x", GUEST_POW_MAX_BITS + 1, &live, None),
            None
        );
    }

    #[test]
    fn error_codes_are_found_wherever_the_api_puts_them() {
        let top = serde_json::json!({"code": "guest_limit", "message": "slow down"});
        assert_eq!(guest_error_code(&top, "error"), "guest_limit");
        let envelope = serde_json::json!({
            "success": false,
            "error": {"code": "CONFLICT", "message": "x", "details": {"code": "guest_trial_used"}}
        });
        assert_eq!(guest_error_code(&envelope, "error"), "guest_trial_used");
        let in_message = serde_json::json!({
            "success": false,
            "error": {"code": "NOT_FOUND", "message": "mcp_guest_disabled: guest trials are off"}
        });
        assert_eq!(guest_error_code(&in_message, "error"), "mcp_guest_disabled");
        let unknown = serde_json::json!({"error": {"code": "BAD_REQUEST"}});
        assert_eq!(guest_error_code(&unknown, "error"), "BAD_REQUEST");
        assert_eq!(guest_error_code(&serde_json::Value::Null, "error"), "error");
    }

    #[test]
    fn success_envelopes_are_unwrapped() {
        let wrapped = serde_json::json!({"success": true, "data": {"url": "u"}});
        assert_eq!(unwrap_success_envelope(wrapped)["url"], "u");
        let bare = serde_json::json!({"url": "u", "data": {"x": 1}});
        assert_eq!(unwrap_success_envelope(bare)["url"], "u");
    }

    #[test]
    fn secrets_never_appear_in_debug_output() {
        let response: GuestStartResponse = serde_json::from_value(serde_json::json!({
            "api_key": "cs_guest_secret",
            "access_token": "jwt-access-secret",
            "refresh_token": "jwt-refresh-secret",
            "user": {"id": "u-1", "is_guest": true},
            "trial": {"allowance": 5000}
        }))
        .unwrap();
        let rendered = format!("{response:?}");
        for secret in ["cs_guest_secret", "jwt-access-secret", "jwt-refresh-secret"] {
            assert!(!rendered.contains(secret));
        }
        assert_eq!(response.user_id().as_deref(), Some("u-1"));
        assert_eq!(response.trial.allowance, Some(5000));
        let handoff: GuestHandoff = serde_json::from_value(serde_json::json!({
            "url": "https://contextstream.io/claim#h=secret&intent=free"
        }))
        .unwrap();
        assert!(!format!("{handoff:?}").contains("secret"));
        assert_eq!(handoff.expires_in, 900);
    }

    /// A one-shot API answering every request with `status_line` and `body`.
    async fn api_answering(status_line: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = vec![0u8; 16 * 1024];
                let _ = socket.read(&mut buffer).await;
                let response = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn guest_refusals_carry_their_code_and_an_old_api_is_unavailable() {
        let api = api_answering(
            "HTTP/1.1 409 Conflict",
            r#"{"success":false,"error":{"code":"CONFLICT","message":"used","details":{"code":"guest_trial_used"}}}"#,
        )
        .await;
        let params = GuestStartParams {
            installation_id: "i".into(),
            source: "mcp_tool".into(),
            client: serde_json::json!({}),
        };
        let error = start_mcp_guest(&api, "c", 1, &params).await.unwrap_err();
        let api_error = error.downcast_ref::<GuestApiError>().unwrap();
        assert_eq!(api_error.code, "guest_trial_used");
        assert_eq!(api_error.status, 409);

        let old = api_answering(
            "HTTP/1.1 404 Not Found",
            r#"{"success":false,"error":{"code":"NOT_FOUND","message":"no route"}}"#,
        )
        .await;
        let error = fetch_guest_challenge(&old).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<GuestApiError>().unwrap().code,
            GUEST_UNAVAILABLE_CODE
        );
    }

    #[tokio::test]
    async fn handoff_parses_a_wrapped_success() {
        let api = api_answering(
            "HTTP/1.1 200 OK",
            r#"{"success":true,"data":{"url":"https://contextstream.io/claim#h=abc&intent=pro","expires_in":900}}"#,
        )
        .await;
        let handoff = create_guest_handoff(&api, "jwt", "pro").await.unwrap();
        assert!(handoff.url.ends_with("intent=pro"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_interval() {
        assert_eq!(default_interval(), 5);
    }

    #[test]
    fn test_default_expires_in() {
        assert_eq!(default_expires_in(), 600);
    }
}

#[cfg(test)]
mod device_portal_tests {
    use super::*;

    #[test]
    fn only_machinestream_setup_on_the_hosted_api_opens_its_console() {
        let response = DeviceLoginResponse {
            device_code: "private-device-code".into(),
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://contextstream.io/device".into(),
            interval: 5,
            expires_in: 600,
        };
        assert_eq!(
            device_approval_url(
                "https://api.contextstream.io",
                Some("machinestream"),
                &response
            ),
            "https://console.machinestream.io/device?user_code=ABCD-EFGH"
        );
        for (api, portal) in [
            ("https://api.contextstream.io", None),
            ("https://api.contextstream.io", Some("unrecognized")),
            ("https://self-hosted.example", Some("machinestream")),
        ] {
            assert_eq!(
                device_approval_url(api, portal, &response),
                response.verification_uri
            );
        }
    }
}
