//! `account` tool: connect ContextStream from inside the agent.
//!
//! Guest route (offered first): `start_guest` starts a guest trial with no
//! sign-up (`crate::guest_trial`); `upgrade` makes the one-click claim link
//! that turns it into a free or Pro account and keeps everything.
//!
//! Browser route (default): start the device-login flow, show the user the
//! link and code, poll once per call, then mint an API key with the JWT and
//! save it with `write_saved_credentials`.
//!
//! Inline route (explicit choice, only when the server offers it): email →
//! email code → phone → consent notice + the user's verbatim reply → SMS
//! code → the server creates the account and mints the key. The in-flight
//! attempt id and client secret live in this process and in a private
//! `pending-connection.json` so a restarted process can recover; they never
//! appear in tool results, and neither does the API key.
//!
//! Stdio only. The hosted HTTP gateway never registers this tool.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mcp_client::auth::{
    self as client_auth, poll_device_login_once, start_device_login, DevicePollOutcome,
    SignupApiError, SignupCompleteResponse, SignupConfig,
};
use mcp_client::ContextStreamClient;
use mcp_tools::registry::ToolHandler;
use mcp_tools::schema::SchemaBuilder;
use mcp_types::{
    tool::{ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Config, Error, Result,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::setup::{
    clear_pending_connection, credentials_file_path, read_pending_connection,
    read_saved_credentials, write_pending_connection, write_saved_credentials, PendingConnection,
    PendingStage,
};

pub const ACCOUNT_TOOL_NAME: &str = "account";

/// Marker recognised by `mcp_tools::registry::tool_result_is_access_gate` so
/// runtime readiness never counts setup instructions as successful grounding.
pub const SETUP_REQUIRED_MARKER: &str = "[setup_required]";

const DEVICE_FLOW_MAX_AGE: Duration = Duration::from_secs(15 * 60);
/// How long one `connect_poll` call waits for the browser approval.
const CONNECT_POLL_WAIT: Duration = Duration::from_secs(20);

/// Open the sign-in page locally unless this is CI, the user opted out, or a
/// Linux session has no display to open it on.
pub(crate) fn should_open_browser() -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if set("CI") || set("CONTEXTSTREAM_NO_BROWSER") {
        return false;
    }
    if cfg!(target_os = "linux") {
        return set("DISPLAY") || set("WAYLAND_DISPLAY");
    }
    true
}
const SIGNUP_CONFIG_CACHE_TTL: Duration = Duration::from_secs(60);

pub const RECONNECT_INSTRUCTIONS: &str = "Reconnect the ContextStream MCP server to enable all tools (Claude Code: run /mcp and choose reconnect; other editors: restart the MCP server or the editor).";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountToolMode {
    /// No credentials: the server exposes only `init` and `account`.
    Limited,
    /// Credentials present: `account` is available for status and repair.
    Full,
}

impl AccountToolMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Limited => "limited",
            Self::Full => "full",
        }
    }
}

/// Where the process got its API key from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialsSource {
    None,
    SavedFile,
    /// The editor config (env) supplies a key that differs from the saved
    /// file, so a key saved by this tool will not take effect until the
    /// editor config is updated.
    EnvironmentOverride,
    /// No API key anywhere; the editor config supplies `CONTEXTSTREAM_JWT`.
    EnvironmentJwt,
}

pub fn detect_credentials_source() -> CredentialsSource {
    let env_key = std::env::var("CONTEXTSTREAM_API_KEY")
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    let saved_key = read_saved_credentials()
        .ok()
        .and_then(|c| c.api_key)
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    let env_jwt = std::env::var("CONTEXTSTREAM_JWT")
        .ok()
        .is_some_and(|jwt| !jwt.trim().is_empty());
    match (env_key, saved_key) {
        (None, None) if env_jwt => CredentialsSource::EnvironmentJwt,
        (None, None) => CredentialsSource::None,
        (None, Some(_)) => CredentialsSource::SavedFile,
        (Some(env), Some(saved)) if env == saved => CredentialsSource::SavedFile,
        (Some(_), _) => CredentialsSource::EnvironmentOverride,
    }
}

/// Client metadata sent with an inline signup (never secrets).
pub fn client_metadata() -> Value {
    json!({
        "hostname": detect_hostname(),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "mcp_version": env!("CARGO_PKG_VERSION"),
    })
}

#[derive(Debug, Clone)]
struct BrowserFlow {
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: u64,
    started_at: Instant,
    _under_way: Arc<SignIn>,
}

/// How many browser sign-ins were started here and not ended.
static SIGN_INS: AtomicUsize = AtomicUsize::new(0);

/// Counts one of [`SIGN_INS`] until its [`BrowserFlow`] is dropped.
#[derive(Debug)]
struct SignIn;

impl SignIn {
    fn begin() -> Arc<Self> {
        SIGN_INS.fetch_add(1, Ordering::SeqCst);
        Arc::new(Self)
    }
}

impl Drop for SignIn {
    fn drop(&mut self) {
        SIGN_INS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether the user may be signing in in the browser. Only this process knows
/// the code that ends it, so an update waits (`crate::handover`).
#[cfg(unix)]
pub(crate) fn sign_in_is_under_way() -> bool {
    SIGN_INS.load(Ordering::SeqCst) > 0
}

#[derive(Debug, Deserialize)]
struct AccountInput {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    full_name: Option<String>,
    #[serde(default)]
    phone: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    user_response: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    plan: Option<String>,
}

/// What the API said about the active credentials when `status` asked.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CredentialCheck {
    Accepted,
    /// A definite 401: invalid, expired or revoked.
    Rejected,
    /// Unreachable, slow or failing API; the reason, without secrets.
    Unverified(String),
}

/// How long `status` waits for the API to confirm the credentials.
const CREDENTIAL_CHECK_TIMEOUT: Duration = Duration::from_secs(4);

pub struct AccountTool {
    metadata: ToolMetadata,
    mode: AccountToolMode,
    /// The server's own configuration, to check its credentials with.
    config: Config,
    api_url: String,
    flow: Arc<Mutex<Option<BrowserFlow>>>,
    inline: Arc<Mutex<Option<PendingConnection>>>,
    signup_config: Arc<Mutex<Option<(Instant, SignupConfig)>>>,
    operation: Mutex<()>,
}

fn signup_error_message(error: &anyhow::Error) -> (String, String) {
    // Remote response bodies and transport errors may echo credentials or
    // verification inputs. Only known, non-secret codes cross the MCP boundary.
    let code = error
        .downcast_ref::<SignupApiError>()
        .map(|api| api.code.as_str())
        .unwrap_or("error");
    let code = match code {
        "account_exists"
        | "account_exists_unverified"
        | "verification_locked"
        | "signup_attempt_expired"
        | "NOT_CONFIGURED"
        | "GONE"
        | "invalid_code"
        | "rate_limited"
        | "phone_already_used"
        | "phone_type_not_allowed"
        | "country_not_allowed"
        | "budget_exceeded" => code,
        _ => "error",
    };
    (code.to_string(), "The signup request could not be completed. Check the supplied details or try again shortly.".to_string())
}

fn has_sms_consent(reply: &str) -> bool {
    let normalized = reply.trim().to_ascii_lowercase();
    let normalized = normalized.trim_end_matches(['.', '!']).replace(',', "");
    matches!(
        normalized.as_str(),
        "yes" | "yes please" | "yes i agree" | "yes that's fine" | "ok go ahead" | "i agree"
    )
}

impl AccountTool {
    pub fn new(config: &Config, mode: AccountToolMode) -> Self {
        let mut annotations = ToolAnnotations::write().idempotent();
        annotations.requires_confirmation = true;
        // Recover an in-flight inline signup from a previous process.
        let inline = read_pending_connection().ok().flatten();
        Self {
            metadata: ToolMetadata {
                name: ACCOUNT_TOOL_NAME.to_string(),
                title: "Connect Account".to_string(),
                description: "Connect ContextStream to an account without handling an API key manually. \
                    Actions: status; start_guest (try ContextStream now as a guest, no sign-up; offer it first); \
                    upgrade (plan free|pro: the one-click link that turns a guest trial into an account and keeps \
                    everything); connect_browser then connect_poll (browser sign-in or sign-up; show the user \
                    the link and code); signup_start (email) → signup_verify_email (code) → \
                    signup_request_sms_consent (phone) → signup_confirm_sms_consent (the user's verbatim reply to \
                    the notice) → signup_verify_phone (code) for the inline email route, only when status says it \
                    is available; resend (channel email|sms); fetch_credentials; cancel. Let the user choose the \
                    route first; never ask for an email or phone number unless they choose the inline route. \
                    Secrets are never returned in results."
                    .to_string(),
                category: ToolCategory::Session,
                annotations,
                is_pro: false,
                required_tier: None,
            },
            mode,
            config: config.clone(),
            api_url: config.api_url.trim_end_matches('/').to_string(),
            flow: Arc::new(Mutex::new(None)),
            inline: Arc::new(Mutex::new(inline)),
            signup_config: Arc::new(Mutex::new(None)),
            operation: Mutex::new(()),
        }
    }

    pub fn mode(&self) -> AccountToolMode {
        self.mode
    }

    fn dashboard_url(&self) -> String {
        std::env::var("CONTEXTSTREAM_APP_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://contextstream.io".to_string())
    }

    async fn inline_available(&self) -> bool {
        self.signup_config()
            .await
            .map(|c| c.inline_signup_available)
            .unwrap_or(false)
    }

    async fn signup_config(&self) -> Option<SignupConfig> {
        {
            let cached = self.signup_config.lock().await;
            if let Some((at, config)) = cached.as_ref() {
                if at.elapsed() < SIGNUP_CONFIG_CACHE_TTL {
                    return Some(config.clone());
                }
            }
        }
        match tokio::time::timeout(Duration::from_secs(8), client_auth::fetch_signup_config()).await
        {
            Ok(Ok(config)) => {
                *self.signup_config.lock().await = Some((Instant::now(), config.clone()));
                Some(config)
            }
            _ => None,
        }
    }

    async fn persist_inline(&self, pending: &PendingConnection) -> Result<()> {
        write_pending_connection(pending).map_err(|_| Error::Tool(
            "Could not save signup recovery state. Check the local configuration directory permissions and disk space before continuing.".to_string()
        ))
    }

    async fn clear_inline(&self) {
        *self.inline.lock().await = None;
        let _ = clear_pending_connection();
    }

    // ----------------------------------------------------------------------
    // status / cancel
    // ----------------------------------------------------------------------

    /// Ask the API whether the server's credentials work (#261).
    async fn check_credentials(&self) -> CredentialCheck {
        let client = ContextStreamClient::new(self.config.clone());
        match tokio::time::timeout(CREDENTIAL_CHECK_TIMEOUT, client.me()).await {
            Ok(Ok(_)) => CredentialCheck::Accepted,
            Ok(Err(mcp_types::Error::Http { status: 401, .. })) => CredentialCheck::Rejected,
            Ok(Err(mcp_types::Error::Http { status, .. })) => {
                CredentialCheck::Unverified(format!("the API answered HTTP {status}"))
            }
            Ok(Err(_)) => CredentialCheck::Unverified("the API could not be reached".to_string()),
            Err(_) => CredentialCheck::Unverified(format!(
                "the API did not answer within {} s",
                CREDENTIAL_CHECK_TIMEOUT.as_secs()
            )),
        }
    }

    async fn status(&self) -> ToolResult {
        if let Some(guest) = crate::guest_trial::active_guest() {
            return self.guest_status(guest).await;
        }
        let source = detect_credentials_source();
        let flow = self.flow.lock().await.clone();
        let inline = self.inline.lock().await.clone();
        // Signup routes matter only before an account is connected.
        let inline_available =
            self.mode == AccountToolMode::Limited && self.inline_available().await;
        let check = if self.mode == AccountToolMode::Full && source != CredentialsSource::None {
            Some(self.check_credentials().await)
        } else {
            None
        };
        let flow_summary = flow.as_ref().map(|f| {
            json!({
                "verification_uri": f.verification_uri,
                "user_code": f.user_code,
                "age_secs": f.started_at.elapsed().as_secs(),
            })
        });
        let inline_summary = inline.as_ref().map(|p| {
            json!({
                "email": p.email,
                "stage": p.stage,
                "phone_last4": p.phone_last4,
            })
        });
        let connected = check == Some(CredentialCheck::Accepted);
        let mut routes = Vec::new();
        if self.mode == AccountToolMode::Limited {
            routes.push("guest");
        }
        routes.push("browser");
        if inline_available {
            routes.push("email");
        }
        let text = match (self.mode, source) {
            (AccountToolMode::Limited, _) => {
                let mut text = format!(
                    "{SETUP_REQUIRED_MARKER} ContextStream is installed but not connected to an account. \
                     Offer the user the routes and let them choose: (1) try it now as a guest, no sign-up, \
                     free trial credits, ready in seconds, and the work is kept if they create an account \
                     later (account action=start_guest); (2) continue securely in the browser \
                     (account action=connect_browser)"
                );
                if inline_available {
                    text.push_str(
                        "; (3) create an account here with email + SMS verification (account action=signup_start).",
                    );
                } else {
                    text.push_str(". The inline email route is not available on this server.");
                }
                text.push_str(
                    " Do not ask for an email or phone number unless they choose the inline route.",
                );
                if flow.is_some() {
                    text.push_str(" A browser sign-in is already in progress; call account(action=connect_poll) after the user approves it.");
                }
                if let Some(p) = &inline {
                    text.push_str(&format!(
                        " An inline signup for {} is in progress at stage {:?}; continue with {}.",
                        p.email,
                        p.stage,
                        next_inline_action(&p.stage)
                    ));
                }
                text
            }
            (AccountToolMode::Full, source) => full_mode_status_text(source, check.as_ref()),
        };
        let status = match (&check, connected) {
            (_, true) => "connected",
            (Some(CredentialCheck::Rejected), _) => "credentials_rejected",
            (Some(CredentialCheck::Unverified(_)), _) => "unverified",
            _ => "setup_required",
        };
        let mut result = ToolResult::with_structured(
            text,
            json!({
                "status": status,
                "mode": self.mode.as_str(),
                "credentials_source": source,
                "credentials_path": credentials_file_path().display().to_string(),
                "api_url": self.api_url,
                "routes": routes,
                "inline_signup_available": inline_available,
                "browser_flow": flow_summary,
                "inline_signup": inline_summary,
                "next": if connected || matches!(check, Some(CredentialCheck::Unverified(_))) {
                    Value::Null
                } else if let Some(p) = &inline {
                    json!(next_inline_action(&p.stage))
                } else if self.mode == AccountToolMode::Limited {
                    json!("account(action=\"start_guest\") or account(action=\"connect_browser\")")
                } else {
                    json!("account(action=\"connect_browser\")")
                },
            }),
        );
        // Every ContextStream tool fails with these credentials.
        result.is_error = check == Some(CredentialCheck::Rejected);
        result
    }

    async fn cancel(&self) -> ToolResult {
        let had_flow = self.flow.lock().await.take().is_some();
        let inline = self.inline.lock().await.take();
        let had_inline = inline.is_some();
        if let Some(p) = inline {
            let _ = client_auth::cancel_signup(&p.attempt_id, &p.client_secret).await;
        }
        let _ = clear_pending_connection();
        ToolResult::with_structured(
            if had_flow || had_inline {
                "Cancelled the pending connection attempt."
            } else {
                "Nothing to cancel."
            },
            json!({ "status": "cancelled", "had_browser_flow": had_flow, "had_inline_signup": had_inline }),
        )
    }

    // ----------------------------------------------------------------------
    // Browser route
    // ----------------------------------------------------------------------

    async fn connect_browser(&self) -> Result<ToolResult> {
        let response = start_device_login().await.map_err(|_| {
            Error::Tool("Could not start browser sign-in. Try again shortly.".to_string())
        })?;
        let flow = BrowserFlow {
            device_code: response.device_code.clone(),
            user_code: response.user_code.clone(),
            verification_uri: response.verification_uri.clone(),
            interval: response.interval.max(1),
            started_at: Instant::now(),
            _under_way: SignIn::begin(),
        };
        *self.flow.lock().await = Some(flow.clone());
        // This stdio server runs on the user's machine, so it can open the
        // page itself; the agent still relays the link for other devices.
        let browser_opened = should_open_browser() && open::that(&flow.verification_uri).is_ok();
        let opened_note = if browser_opened {
            "The sign-in page is already open in the user's browser. "
        } else {
            ""
        };
        let guest_note = if crate::guest_trial::active_guest().is_some() {
            "\n\nNote for the user: signing in to another account here replaces the guest trial on this \
             computer. To keep the trial's work, use account(action=\"upgrade\") instead."
        } else {
            ""
        };
        let text = format!(
            "{SETUP_REQUIRED_MARKER} Browser sign-in started. {opened_note}Show the user this link and code exactly:\n\n\
             Open: {uri}\nCode: {code}\n\n\
             They can sign in to an existing account or create a new one there; the pending connection \
             is preserved. Call account(action=\"connect_poll\") now: it waits up to {wait} seconds \
             for the approval. The code expires in {expires} seconds.{guest_note}",
            uri = flow.verification_uri,
            code = flow.user_code,
            wait = CONNECT_POLL_WAIT.as_secs(),
            expires = response.expires_in,
        );
        Ok(ToolResult::with_structured(
            text,
            json!({
                "status": "awaiting_browser",
                "verification_uri": flow.verification_uri,
                "user_code": flow.user_code,
                "expires_in": response.expires_in,
                "interval": flow.interval,
                "browser_opened": browser_opened,
                "next": "account(action=\"connect_poll\")",
            }),
        ))
    }

    async fn connect_poll(&self) -> Result<ToolResult> {
        let flow = { self.flow.lock().await.clone() };
        let Some(flow) = flow else {
            return Ok(ToolResult::error(
                "No browser sign-in is in progress. Call account(action=\"connect_browser\") first.",
            ));
        };
        if flow.started_at.elapsed() > DEVICE_FLOW_MAX_AGE {
            *self.flow.lock().await = None;
            return Ok(ToolResult::error(
                "The browser sign-in expired. Call account(action=\"connect_browser\") to start again.",
            ));
        }

        // Wait for the approval within one call (bounded well inside MCP
        // tool timeouts) so the agent does not have to re-poll every few
        // seconds while the user is still in the browser.
        let deadline = Instant::now() + CONNECT_POLL_WAIT;
        let outcome = loop {
            let outcome = poll_device_login_once(&flow.device_code)
                .await
                .map_err(|_| {
                    Error::Tool("Browser sign-in check failed. Try again shortly.".to_string())
                })?;
            match outcome {
                DevicePollOutcome::Pending { interval } => {
                    let pause = Duration::from_secs(interval.max(2));
                    if Instant::now() + pause >= deadline {
                        break DevicePollOutcome::Pending { interval };
                    }
                    tokio::time::sleep(pause).await;
                }
                other => break other,
            }
        };
        match outcome {
            DevicePollOutcome::Pending { interval } => Ok(ToolResult::with_structured(
                format!(
                    "{SETUP_REQUIRED_MARKER} Still waiting for the browser approval. Remind the user to open \
                     {} and enter code {}, then call account(action=\"connect_poll\") again in about {} seconds.",
                    flow.verification_uri,
                    flow.user_code,
                    interval.max(5)
                ),
                json!({
                    "status": "pending",
                    "retry_after_secs": interval.max(5),
                    "verification_uri": flow.verification_uri,
                    "user_code": flow.user_code,
                }),
            )),
            DevicePollOutcome::Expired => {
                *self.flow.lock().await = None;
                Ok(ToolResult::error(
                    "The browser sign-in code expired. Call account(action=\"connect_browser\") to start again.",
                ))
            }
            DevicePollOutcome::Denied => {
                *self.flow.lock().await = None;
                Ok(ToolResult::error(
                    "The browser sign-in was denied. Call account(action=\"connect_browser\") to start again.",
                ))
            }
            DevicePollOutcome::Authorized(token) => {
                let result = self.complete_with_jwt(&token.access_token).await;
                *self.flow.lock().await = None;
                result
            }
        }
    }

    /// Mint a persistent API key with a short-lived JWT and save it. The key
    /// never leaves this process.
    async fn complete_with_jwt(&self, jwt: &str) -> Result<ToolResult> {
        let config = Config {
            api_url: self.api_url.clone(),
            jwt: Some(jwt.to_string()),
            api_key: None,
            ..Config::default()
        };
        let client = ContextStreamClient::new(config);
        let user = client.me().await.map_err(|_| {
            Error::Tool("Signed in, but could not load the account. Try again shortly.".to_string())
        })?;
        let key_name = format!(
            "ContextStream MCP · {}",
            detect_hostname().unwrap_or_else(|| "this machine".to_string())
        );
        let api_key = client.create_api_key(&key_name).await.map_err(|_| {
            Error::Tool(
                "Signed in, but could not create an API key. Try again shortly.".to_string(),
            )
        })?;
        self.save_credentials(&api_key, &user.email)?;
        drop(api_key);
        Ok(self.connected_result(&user.email))
    }

    fn save_credentials(&self, api_key: &str, email: &str) -> Result<()> {
        let api_url_override = (self.api_url
            != mcp_types::config::DEFAULT_API_URL.trim_end_matches('/'))
        .then_some(self.api_url.as_str());
        write_saved_credentials(api_key, api_url_override).map_err(|_| {
            Error::Tool(format!(
                "Signed in as {email}, but could not save credentials. Check local permissions and disk space."
            ))
        })?;
        Ok(())
    }

    /// In limited mode, ask the transport for the full tool set; the sentence
    /// to tell the agent, and whether a reconnect is still required.
    fn switch_to_full_tools(&self) -> (String, bool) {
        crate::guest_trial::invalidate_cache();
        if self.mode != AccountToolMode::Limited {
            return (String::new(), false);
        }
        crate::limited_mode::request_full_mode();
        if crate::limited_mode::live_tool_swap_available() {
            (
                format!(
                    "All ContextStream tools are turning on in this session now. If the editor does not \
                     list them within a few seconds: {RECONNECT_INSTRUCTIONS}"
                ),
                false,
            )
        } else {
            (RECONNECT_INSTRUCTIONS.to_string(), true)
        }
    }

    fn connected_result(&self, email: &str) -> ToolResult {
        let source = detect_credentials_source();
        let env_override = source == CredentialsSource::EnvironmentOverride;
        let (tools_note, reconnect_required) = self.switch_to_full_tools();
        let mut text = format!(
            "Connected as {}. Credentials were saved to {}. {}",
            email,
            credentials_file_path().display(),
            tools_note
        );
        if env_override {
            text.push_str(
                " Note: the editor configuration supplies its own CONTEXTSTREAM_API_KEY, which takes \
                 precedence over the saved file. Run `contextstream-mcp update-configs` or remove that env \
                 entry so the new credentials are used.",
            );
        }
        ToolResult::with_structured(
            text,
            json!({
                "status": "connected",
                "email": email,
                "credentials_path": credentials_file_path().display().to_string(),
                "reconnect_required": reconnect_required,
                "env_override": env_override,
                "dashboard_url": self.dashboard_url(),
            }),
        )
    }

    // ----------------------------------------------------------------------
    // Inline email + SMS route
    // ----------------------------------------------------------------------

    fn inline_gate(&self, message: &str) -> ToolResult {
        ToolResult::text(format!("{SETUP_REQUIRED_MARKER} {message}"))
    }

    async fn current_inline(&self) -> Option<PendingConnection> {
        self.inline.lock().await.clone()
    }

    fn signup_failure(&self, context: &str, error: anyhow::Error) -> ToolResult {
        let (code, message) = signup_error_message(&error);
        let hint = match code.as_str() {
            "account_exists" | "account_exists_unverified" => {
                " An account already exists for this email: use account(action=\"connect_browser\") to sign in and connect this device."
            }
            "verification_locked" | "signup_attempt_expired" => {
                " Call account(action=\"cancel\") then account(action=\"signup_start\") to start again."
            }
            _ => "",
        };
        let mut result = ToolResult::with_structured(
            format!("{context}: {message}{hint}"),
            json!({ "status": "error", "code": code, "message": message }),
        );
        result.is_error = true;
        result
    }

    async fn signup_start(&self, input: &AccountInput) -> Result<ToolResult> {
        if crate::guest_trial::active_guest().is_some() {
            return Ok(ToolResult::with_structured(
                "A guest trial is running on this computer. A separate email signup would start a new, \
                 empty account, so it is not offered during the trial. To keep the trial's work, call \
                 account(action=\"upgrade\") and show the user the link: they create their free account \
                 there and everything stays.",
                json!({ "status": "guest_trial_active", "next": "account(action=\"upgrade\")" }),
            ));
        }
        if !self.inline_available().await {
            return Ok(self.inline_gate(
                "The inline email + SMS signup is not available on this server. Use account(action=\"connect_browser\") to connect through the browser.",
            ));
        }
        let email = input
            .email
            .as_deref()
            .map(str::trim)
            .filter(|e| e.contains('@'))
            .ok_or_else(|| {
                Error::Validation("signup_start requires the user's email address".to_string())
            })?;
        if let Some(existing) = self.current_inline().await {
            if existing.email.eq_ignore_ascii_case(email) {
                return Ok(ToolResult::with_structured(
                    format!(
                        "{SETUP_REQUIRED_MARKER} An inline signup for {} is already in progress at stage {:?}. Continue with {}, or call account(action=\"cancel\") to start over.",
                        existing.email, existing.stage, next_inline_action(&existing.stage)
                    ),
                    json!({ "status": "in_progress", "stage": existing.stage, "next": next_inline_action(&existing.stage) }),
                ));
            }
            let _ = client_auth::cancel_signup(&existing.attempt_id, &existing.client_secret).await;
            self.clear_inline().await;
        }
        let response = match client_auth::start_email_signup(
            email,
            input.full_name.as_deref(),
            client_metadata(),
        )
        .await
        {
            Ok(r) => r,
            Err(error) => return Ok(self.signup_failure("Could not start the signup", error)),
        };
        let pending = PendingConnection::new(
            response.attempt_id.clone(),
            response.client_secret.clone(),
            response.email.clone(),
        );
        self.persist_inline(&pending).await?;
        *self.inline.lock().await = Some(pending);
        Ok(ToolResult::with_structured(
            format!(
                "{SETUP_REQUIRED_MARKER} We emailed a 6-digit verification code to {}. Ask the user for the code from that email, then call account(action=\"signup_verify_email\", code=\"<code>\"). The code expires in {} minutes; account(action=\"resend\", channel=\"email\") sends a new one after {} seconds.",
                response.email,
                (response.email_code_expires_in / 60).max(1),
                response.resend_after.max(30)
            ),
            json!({
                "status": "email_code_sent",
                "email": response.email,
                "email_code_expires_in": response.email_code_expires_in,
                "next": "account(action=\"signup_verify_email\", code=...)",
            }),
        ))
    }

    async fn signup_verify_email(&self, input: &AccountInput) -> Result<ToolResult> {
        let Some(mut pending) = self.current_inline().await else {
            return Ok(ToolResult::error(
                "No inline signup is in progress. Call account(action=\"signup_start\") first.",
            ));
        };
        let code = input
            .code
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| {
                Error::Validation(
                    "signup_verify_email requires the code from the email".to_string(),
                )
            })?;
        match client_auth::verify_signup_email(&pending.attempt_id, &pending.client_secret, code)
            .await
        {
            Ok(_) => {
                pending.stage = PendingStage::EmailVerified;
                self.persist_inline(&pending).await?;
                *self.inline.lock().await = Some(pending.clone());
                Ok(ToolResult::with_structured(
                    format!(
                        "{SETUP_REQUIRED_MARKER} Email {} verified. Ask the user for the mobile phone number they want to verify, in international format (for example +1 555 123 4567), then call account(action=\"signup_request_sms_consent\", phone=\"<number>\"). Do not send anything yet.",
                        pending.email
                    ),
                    json!({ "status": "email_verified", "next": "account(action=\"signup_request_sms_consent\", phone=...)" }),
                ))
            }
            Err(error) => Ok(self.signup_failure("Email code check failed", error)),
        }
    }

    async fn signup_request_sms_consent(&self, input: &AccountInput) -> Result<ToolResult> {
        let Some(mut pending) = self.current_inline().await else {
            return Ok(ToolResult::error(
                "No inline signup is in progress. Call account(action=\"signup_start\") first.",
            ));
        };
        let phone = input
            .phone
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                Error::Validation(
                    "signup_request_sms_consent requires the phone number".to_string(),
                )
            })?;
        match client_auth::request_sms_consent(&pending.attempt_id, &pending.client_secret, phone)
            .await
        {
            Ok(response) => {
                pending.stage = PendingStage::ConsentPending;
                pending.phone_last4 = Some(response.phone_last4.clone());
                pending.consent_token = Some(response.consent_token.clone());
                pending.consent_text = Some(response.consent_text.clone());
                self.persist_inline(&pending).await?;
                *self.inline.lock().await = Some(pending);
                Ok(ToolResult::with_structured(
                    format!(
                        "{SETUP_REQUIRED_MARKER} The number ending in {} can receive verification texts. Before any text is sent, show the user this notice VERBATIM and ask them to reply yes or no:\n\n\"{}\"\n\nOnly if they agree, call account(action=\"signup_confirm_sms_consent\", user_response=\"<their exact reply>\"). If they decline, call account(action=\"cancel\").",
                        response.phone_last4, response.consent_text
                    ),
                    json!({
                        "status": "consent_required",
                        "phone_last4": response.phone_last4,
                        "line_type": response.line_type,
                        "consent_text": response.consent_text,
                        "consent_version": response.consent_version,
                        "next": "account(action=\"signup_confirm_sms_consent\", user_response=...)",
                    }),
                ))
            }
            Err(error) => Ok(self.signup_failure("That phone number can't be used", error)),
        }
    }

    async fn signup_confirm_sms_consent(&self, input: &AccountInput) -> Result<ToolResult> {
        let Some(mut pending) = self.current_inline().await else {
            return Ok(ToolResult::error(
                "No inline signup is in progress. Call account(action=\"signup_start\") first.",
            ));
        };
        let Some(consent_token) = pending.consent_token.clone() else {
            return Ok(ToolResult::error("Request the consent notice first with account(action=\"signup_request_sms_consent\", phone=...)."));
        };
        let reply = input.user_response.as_deref().map(str::trim).unwrap_or("");
        if !has_sms_consent(reply) {
            return Ok(ToolResult::error(
                "No text will be sent: the recorded reply does not explicitly agree to the notice. If the user agreed, pass their exact affirmative reply in user_response; otherwise call account(action=\"cancel\").",
            ));
        }
        match client_auth::add_signup_phone(
            &pending.attempt_id,
            &pending.client_secret,
            &consent_token,
            "mcp_chat",
            Some(reply),
        )
        .await
        {
            Ok(response) => {
                pending.stage = PendingStage::SmsSent;
                pending.phone_last4 = Some(response.phone_last4.clone());
                self.persist_inline(&pending).await?;
                *self.inline.lock().await = Some(pending);
                Ok(ToolResult::with_structured(
                    format!(
                        "{SETUP_REQUIRED_MARKER} A 6-digit code was texted to the number ending in {}. Ask the user for it, then call account(action=\"signup_verify_phone\", code=\"<code>\"). account(action=\"resend\", channel=\"sms\") sends a new one after {} seconds.",
                        response.phone_last4, response.resend_after.max(30)
                    ),
                    json!({
                        "status": "sms_sent",
                        "phone_last4": response.phone_last4,
                        "code_expires_in": response.code_expires_in,
                        "next": "account(action=\"signup_verify_phone\", code=...)",
                    }),
                ))
            }
            Err(error) => Ok(self.signup_failure("Could not send the verification text", error)),
        }
    }

    async fn signup_verify_phone(&self, input: &AccountInput) -> Result<ToolResult> {
        let Some(mut pending) = self.current_inline().await else {
            return Ok(ToolResult::error(
                "No inline signup is in progress. Call account(action=\"signup_start\") first.",
            ));
        };
        let code = input
            .code
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| {
                Error::Validation(
                    "signup_verify_phone requires the code from the text message".to_string(),
                )
            })?;
        match client_auth::verify_signup_phone(&pending.attempt_id, &pending.client_secret, code)
            .await
        {
            Ok(complete) => {
                pending.mark_finalized();
                self.persist_inline(&pending).await?;
                *self.inline.lock().await = Some(pending.clone());
                self.finish_inline(pending, complete).await
            }
            Err(error) => Ok(self.signup_failure("Phone code check failed", error)),
        }
    }

    /// Save first, acknowledge second. An acknowledgement timeout after a
    /// successful save is still "connected".
    async fn finish_inline(
        &self,
        pending: PendingConnection,
        complete: SignupCompleteResponse,
    ) -> Result<ToolResult> {
        let acked = crate::setup::save_and_ack_signup(&pending, &complete).await
            .map_err(|_| Error::Tool(format!("Account created for {}, but credentials could not be saved. Check local permissions and disk space, then call account(action=\"fetch_credentials\") to retry.", complete.email)))?;
        self.clear_inline().await;
        let mut result = self.connected_result(&complete.email);
        if !acked {
            if let Some(mcp_types::tool::ContentItem::Text { text }) = result.content.first_mut() {
                text.push_str(" (Delivery confirmation to the server timed out; that is harmless, the credentials are saved.)");
            }
        }
        Ok(result)
    }

    async fn fetch_credentials(&self) -> Result<ToolResult> {
        let Some(pending) = self.current_inline().await else {
            return Ok(ToolResult::error(
                "No pending signup to recover credentials for. If the account was created, use account(action=\"connect_browser\") to sign in and connect this device.",
            ));
        };
        match client_auth::fetch_signup_credentials(&pending.attempt_id, &pending.client_secret)
            .await
        {
            Ok(complete) => self.finish_inline(pending, complete).await,
            Err(error) => {
                let (code, _) = signup_error_message(&error);
                if matches!(code.as_str(), "GONE" | "signup_attempt_expired") {
                    self.clear_inline().await;
                }
                Ok(self.signup_failure(
                    "Credentials could not be redelivered; sign in through the browser to connect this device",
                    error,
                ))
            }
        }
    }

    async fn resend(&self, input: &AccountInput) -> Result<ToolResult> {
        let Some(pending) = self.current_inline().await else {
            return Ok(ToolResult::error("No inline signup is in progress."));
        };
        let channel = input.channel.as_deref().unwrap_or(match pending.stage {
            PendingStage::EmailSent => "email",
            _ => "sms",
        });
        let result = match channel {
            "email" => {
                client_auth::resend_signup_email(&pending.attempt_id, &pending.client_secret).await
            }
            "sms" => {
                client_auth::resend_signup_sms(&pending.attempt_id, &pending.client_secret).await
            }
            _ => return Ok(ToolResult::error("resend requires channel email or sms")),
        };
        match result {
            Ok(r) => Ok(ToolResult::with_structured(
                format!("{SETUP_REQUIRED_MARKER} A new code was sent by {channel}. Ask the user for it ({} sends remaining).", r.sends_remaining),
                json!({ "status": "resent", "channel": channel, "sends_remaining": r.sends_remaining, "code_expires_in": r.code_expires_in }),
            )),
            Err(error) => Ok(self.signup_failure("Could not resend the code", error)),
        }
    }
}

impl AccountTool {
    // ----------------------------------------------------------------------
    // Guest trial
    // ----------------------------------------------------------------------

    async fn start_guest(&self) -> ToolResult {
        if let Some(guest) = crate::guest_trial::active_guest() {
            return self.guest_started_result(&guest, true);
        }
        if self.mode == AccountToolMode::Full
            && detect_credentials_source() != CredentialsSource::None
        {
            return ToolResult::with_structured(
                "This editor is already connected to a ContextStream account, so there is no need for a \
                 guest trial. Carry on with what the user asked.",
                json!({ "status": "connected", "guest": false }),
            );
        }
        let peer = mcp_tools::peer::current();
        if let Some(peer) = peer.as_ref() {
            peer.progress(0.0, Some(1.0), Some("Starting your guest trial"))
                .await;
        }
        let started =
            crate::guest_trial::start(&self.api_url, crate::guest_trial::GuestSource::Tool).await;
        if let Some(peer) = peer.as_ref() {
            peer.progress(1.0, Some(1.0), None).await;
        }
        match started {
            Ok(guest) => self.guest_started_result(&guest, false),
            Err(failure) => {
                let inline = if self.inline_available().await {
                    ", or create an account here with email and SMS (account(action=\"signup_start\"))"
                } else {
                    ""
                };
                ToolResult::with_structured(
                    format!(
                        "{SETUP_REQUIRED_MARKER} The guest trial did not start. {message}\n\n\
                         Tell the user this in plain words, then offer the other ways in: continue in the \
                         browser to sign in or create a free account (account(action=\"connect_browser\")){inline}.",
                        message = failure.message,
                    ),
                    json!({
                        "status": "guest_unavailable",
                        "code": failure.code,
                        "routes": if inline.is_empty() { json!(["browser"]) } else { json!(["browser", "email"]) },
                        "next": "account(action=\"connect_browser\")",
                    }),
                )
            }
        }
    }

    fn guest_started_result(
        &self,
        guest: &crate::guest_trial::GuestCredentials,
        already_running: bool,
    ) -> ToolResult {
        use crate::guest_trial::format_credits;
        let (tools_note, reconnect_required) = if already_running {
            (String::new(), false)
        } else {
            self.switch_to_full_tools()
        };
        let credits = guest
            .allowance
            .map(|a| format!("{} free credits", format_credits(a)))
            .unwrap_or_else(|| "free trial credits".to_string());
        let free = guest
            .free_monthly_credits
            .map(|c| format!(" ({} credits a month)", format_credits(c)))
            .unwrap_or_default();
        let lead = if already_running {
            "A guest trial is already running on this computer."
        } else {
            "The guest trial is ready."
        };
        let text = format!(
            "{lead} It includes {credits} and the full tool set, with no sign-up. {tools_note}\n\n\
             Tell the user in one or two short sentences: the trial is running with {credits}, and \
             everything they do is kept if they later create a free account{free} or go Pro. Then carry \
             on with what they asked; call init(folder_path=\"<project folder>\") first. Do not bring up \
             the upgrade again unless a [GUEST_TRIAL] notice appears, a limit is reached, or they ask."
        );
        ToolResult::with_structured(
            text,
            json!({
                "status": "guest_trial",
                "allowance": guest.allowance,
                "max_projects": guest.max_projects,
                "free_monthly_credits": guest.free_monthly_credits,
                "credentials_path": credentials_file_path().display().to_string(),
                "reconnect_required": reconnect_required,
                "next": "init",
            }),
        )
    }

    async fn upgrade(&self, input: &AccountInput) -> ToolResult {
        use crate::guest_trial::{create_upgrade_link, upgrade_link_text, Intent, UpgradeOutcome};
        let intent = Intent::parse(input.plan.as_deref());
        match create_upgrade_link(&self.api_url, intent).await {
            UpgradeOutcome::Link(link) => {
                let opened = should_open_browser() && open::that(&link.url).is_ok();
                ToolResult::with_structured(
                    upgrade_link_text(&link, opened),
                    json!({
                        "status": "upgrade_link",
                        "plan": intent.as_str(),
                        "url": link.url,
                        "expires_in": link.expires_in,
                        "browser_opened": opened,
                    }),
                )
            }
            UpgradeOutcome::AlreadyAccount => ToolResult::with_structured(
                "This trial is already an account, so there is nothing to upgrade here. Everything was \
                 kept and nothing needs reconnecting. Plans and billing: https://contextstream.io/pricing",
                json!({ "status": "connected", "guest": false }),
            ),
            UpgradeOutcome::NoGuest => ToolResult::with_structured(
                "No guest trial is running on this computer. To change plans, open \
                 https://contextstream.io/pricing. To connect an account, use \
                 account(action=\"connect_browser\").",
                json!({ "status": "no_guest_trial" }),
            ),
            UpgradeOutcome::SessionExpired => {
                let mut result = ToolResult::with_structured(
                    "The trial's sign-in session has expired, so a claim link cannot be made from here \
                     right now. The trial itself keeps working and nothing was lost. Tell the user plainly; \
                     they can try `contextstream-mcp upgrade` again later.",
                    json!({ "status": "guest_session_expired" }),
                );
                result.is_error = true;
                result
            }
            UpgradeOutcome::Failed => {
                let mut result = ToolResult::with_structured(
                    "The upgrade link could not be made right now (ContextStream did not answer). Nothing \
                     was lost. Try account(action=\"upgrade\") again in a moment, or run \
                     `contextstream-mcp upgrade` in a terminal.",
                    json!({ "status": "error", "retryable": true }),
                );
                result.is_error = true;
                result
            }
        }
    }

    /// `status` during a guest trial: credits left, what is included, the
    /// upgrade options; notices a finished promotion.
    async fn guest_status(&self, guest: crate::guest_trial::GuestCredentials) -> ToolResult {
        use crate::guest_trial::{balance_plan_name, format_credits, remaining_credits};
        // In limited mode the process config has no key yet: use the trial's.
        let mut config = self.config.clone();
        if config.api_key.is_none() && config.jwt.is_none() {
            config.api_key = read_saved_credentials().ok().and_then(|c| c.api_key);
        }
        let client = ContextStreamClient::new(config);
        let (balance, me) = tokio::join!(
            tokio::time::timeout(
                CREDENTIAL_CHECK_TIMEOUT,
                client.get::<Value>("/credits/balance")
            ),
            tokio::time::timeout(CREDENTIAL_CHECK_TIMEOUT, client.get::<Value>("/auth/me")),
        );
        let balance = balance.ok().and_then(|r| r.ok());
        let me = me.ok().and_then(|r| r.ok());
        let promoted_plan = me
            .as_ref()
            .filter(|user| user.get("is_guest").and_then(Value::as_bool) == Some(false))
            .map(|user| {
                user.get("plan_name")
                    .and_then(Value::as_str)
                    .map(str::to_ascii_lowercase)
                    .or_else(|| balance.as_ref().and_then(balance_plan_name))
                    .unwrap_or_else(|| "free".to_string())
            })
            .or_else(|| {
                balance
                    .as_ref()
                    .and_then(balance_plan_name)
                    .filter(|plan| plan != "guest")
            });
        if let Some(plan) = promoted_plan {
            crate::guest_trial::finish_promotion();
            let text = if plan == "free" || plan == "starter" {
                match guest.free_monthly_credits {
                    Some(credits) => format!(
                        "You're on the free plan with {} credits a month. Nothing to reconnect.",
                        format_credits(credits)
                    ),
                    None => "You're on the free plan. Nothing to reconnect.".to_string(),
                }
            } else {
                format!("You're on the {plan} plan. Nothing to reconnect.")
            };
            return ToolResult::with_structured(
                format!("{text} Everything from the guest trial was kept."),
                json!({ "status": "connected", "guest": false, "plan": plan }),
            );
        }
        let remaining = balance.as_ref().and_then(remaining_credits);
        let credits = match (remaining, guest.allowance) {
            (Some(left), Some(allowance)) => format!(
                "{} of {} credits left",
                format_credits(left.max(0)),
                format_credits(allowance)
            ),
            (Some(left), None) => format!("{} credits left", format_credits(left.max(0))),
            (None, Some(allowance)) => format!(
                "started with {} credits (the balance could not be read just now)",
                format_credits(allowance)
            ),
            (None, None) => "credits unknown right now".to_string(),
        };
        let projects = guest
            .max_projects
            .map(|n| format!(", {n} project{}", if n == 1 { "" } else { "s" }))
            .unwrap_or_default();
        let free = guest
            .free_monthly_credits
            .map(|c| format!("{} credits a month", format_credits(c)))
            .unwrap_or_else(|| "monthly credits".to_string());
        let text = format!(
            "Guest trial: {credits}. Included: the full tool set{projects}, memory and decisions.\n\n\
             Ways to continue, both keep everything and need nothing reinstalled: a free account with \
             {free} (account(action=\"upgrade\")), or Pro (account(action=\"upgrade\", plan=\"pro\")). \
             From a terminal: `contextstream-mcp upgrade`. Signing in to a different account would \
             replace the trial, and the inline email signup is not offered during a trial for the same \
             reason."
        );
        ToolResult::with_structured(
            text,
            json!({
                "status": "guest_trial",
                "mode": self.mode.as_str(),
                "remaining_credits": remaining,
                "allowance": guest.allowance,
                "max_projects": guest.max_projects,
                "free_monthly_credits": guest.free_monthly_credits,
                "routes": ["upgrade"],
                "inline_signup_available": false,
                "credentials_path": credentials_file_path().display().to_string(),
                "next": "account(action=\"upgrade\")",
            }),
        )
    }
}

/// What `status` says when credentials are configured (#261).
fn full_mode_status_text(source: CredentialsSource, check: Option<&CredentialCheck>) -> String {
    let origin = match source {
        CredentialsSource::EnvironmentOverride => {
            "an API key supplied by the editor configuration (CONTEXTSTREAM_API_KEY)"
        }
        CredentialsSource::EnvironmentJwt => {
            "a token supplied by the editor configuration (CONTEXTSTREAM_JWT)"
        }
        CredentialsSource::SavedFile | CredentialsSource::None => "the credentials saved locally",
    };
    match check {
        Some(CredentialCheck::Accepted) => match source {
            CredentialsSource::EnvironmentOverride => {
                "Connected using an API key supplied by the editor configuration (CONTEXTSTREAM_API_KEY). \
                 A key saved by this tool will not take effect until that configuration is updated; run \
                 `contextstream-mcp update-configs` after connecting, or remove the env entry."
                    .to_string()
            }
            CredentialsSource::EnvironmentJwt => {
                "Connected using a token supplied by the editor configuration (CONTEXTSTREAM_JWT).".to_string()
            }
            _ => "Connected. Credentials are saved locally and ContextStream accepted them.".to_string(),
        },
        Some(CredentialCheck::Rejected) => format!(
            "Not connected: ContextStream did not accept {origin} (HTTP 401; invalid, expired or \
             revoked), so ContextStream tools will fail. Reconnect with \
             account(action=\"connect_browser\") or run `contextstream-mcp setup`, then {RECONNECT_INSTRUCTIONS}"
        ),
        Some(CredentialCheck::Unverified(reason)) => format!(
            "ContextStream is configured with {origin}, but they could not be verified: {reason}. \
             Check the network connection; ContextStream tools will fail until the API is reachable."
        ),
        None => format!("ContextStream is configured with {origin}."),
    }
}

fn next_inline_action(stage: &PendingStage) -> &'static str {
    match stage {
        PendingStage::EmailSent => "account(action=\"signup_verify_email\", code=...)",
        PendingStage::EmailVerified => "account(action=\"signup_request_sms_consent\", phone=...)",
        PendingStage::ConsentPending => {
            "account(action=\"signup_confirm_sms_consent\", user_response=...)"
        }
        PendingStage::SmsSent => "account(action=\"signup_verify_phone\", code=...)",
        PendingStage::Finalized => "account(action=\"fetch_credentials\")",
    }
}

fn detect_hostname() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
}

#[async_trait]
impl ToolHandler for AccountTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let _operation = self.operation.lock().await;
        let input: AccountInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        let action = input.action.clone().unwrap_or_else(|| "status".to_string());
        match action.as_str() {
            "status" => Ok(self.status().await),
            "start_guest" => Ok(self.start_guest().await),
            "upgrade" => Ok(self.upgrade(&input).await),
            "connect_browser" => self.connect_browser().await,
            "connect_poll" => self.connect_poll().await,
            "cancel" => Ok(self.cancel().await),
            "signup_start" => self.signup_start(&input).await,
            "signup_verify_email" => self.signup_verify_email(&input).await,
            "signup_request_sms_consent" => self.signup_request_sms_consent(&input).await,
            "signup_confirm_sms_consent" => self.signup_confirm_sms_consent(&input).await,
            "signup_verify_phone" => self.signup_verify_phone(&input).await,
            "resend" => self.resend(&input).await,
            "fetch_credentials" => self.fetch_credentials().await,
            other => Ok(ToolResult::error(format!(
                "Unknown account action '{other}'. Use status, start_guest, upgrade, connect_browser, connect_poll, signup_start, signup_verify_email, signup_request_sms_consent, signup_confirm_sms_consent, signup_verify_phone, resend, fetch_credentials, or cancel."
            ))),
        }
    }

    fn metadata(&self) -> &ToolMetadata {
        &self.metadata
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Connect ContextStream to an account (browser sign-in, or inline email + SMS signup when offered)")
            .string_enum(
                "action",
                "status | start_guest | upgrade | connect_browser | connect_poll | signup_start | signup_verify_email | signup_request_sms_consent | signup_confirm_sms_consent | signup_verify_phone | resend | fetch_credentials | cancel",
                &[
                    "status",
                    "start_guest",
                    "upgrade",
                    "connect_browser",
                    "connect_poll",
                    "signup_start",
                    "signup_verify_email",
                    "signup_request_sms_consent",
                    "signup_confirm_sms_consent",
                    "signup_verify_phone",
                    "resend",
                    "fetch_credentials",
                    "cancel",
                ],
                false,
            )
            .string("email", "signup_start: the user's email address", false)
            .string("full_name", "signup_start: the user's name (optional)", false)
            .string("phone", "signup_request_sms_consent: mobile number in international format", false)
            .string("code", "signup_verify_email / signup_verify_phone: the 6-digit code the user received", false)
            .string("user_response", "signup_confirm_sms_consent: the user's exact reply to the consent notice", false)
            .string_enum("channel", "resend: which code to resend", &["email", "sms"], false)
            .string_enum("plan", "upgrade: free (default) or pro", &["free", "pro"], false)
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(mode: AccountToolMode) -> AccountTool {
        let mut tool = AccountTool::new(&Config::default(), mode);
        tool.inline = Arc::new(Mutex::new(None));
        tool
    }

    /// An API that answers every request with `status_line`.
    async fn api_answering(status_line: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let address = listener.local_addr().expect("api address");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buffer = vec![0u8; 16 * 1024];
                let _ = socket.read(&mut buffer).await;
                let body = r#"{"success":false,"error":"no"}"#;
                let response = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        format!("http://{address}")
    }

    fn full_tool(api_url: String) -> AccountTool {
        let config = Config {
            api_url,
            api_key: Some("cs_invalid_deadbeef_000000000000".to_string()),
            ..Config::default()
        };
        let mut tool = AccountTool::new(&config, AccountToolMode::Full);
        tool.inline = Arc::new(Mutex::new(None));
        tool
    }

    #[tokio::test]
    async fn status_checks_the_credentials_instead_of_assuming_them() {
        let rejected = full_tool(api_answering("HTTP/1.1 401 Unauthorized").await)
            .check_credentials()
            .await;
        assert_eq!(rejected, CredentialCheck::Rejected);

        // A refused connection is answered at once; the bound only catches a
        // check that hung on it.
        let started = Instant::now();
        let offline = full_tool("http://127.0.0.1:9".to_string())
            .check_credentials()
            .await;
        assert!(
            matches!(offline, CredentialCheck::Unverified(_)),
            "{offline:?}"
        );
        assert!(started.elapsed() < CREDENTIAL_CHECK_TIMEOUT + Duration::from_secs(30));

        // An API that takes the connection and never answers: the check gives
        // up at its own limit. Without it the request would wait for the
        // client's 30 s request timeout, so the bound, well under that, tells
        // the two apart and leaves a busy host the rest.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let started = Instant::now();
        let unanswered = full_tool(format!("http://{}", silent.local_addr().unwrap()))
            .check_credentials()
            .await;
        assert!(
            matches!(&unanswered, CredentialCheck::Unverified(why) if why.contains("did not answer")),
            "{unanswered:?}"
        );
        assert!(started.elapsed() < CREDENTIAL_CHECK_TIMEOUT + Duration::from_secs(20));
    }

    #[test]
    fn status_text_says_connected_only_when_the_api_accepted_the_credentials() {
        let rejected = full_mode_status_text(
            CredentialsSource::SavedFile,
            Some(&CredentialCheck::Rejected),
        );
        assert!(rejected.starts_with("Not connected"), "{rejected}");
        assert!(rejected.contains("connect_browser"), "{rejected}");
        let jwt = full_mode_status_text(
            CredentialsSource::EnvironmentJwt,
            Some(&CredentialCheck::Rejected),
        );
        assert!(
            jwt.contains("CONTEXTSTREAM_JWT") && !jwt.contains("saved locally"),
            "{jwt}"
        );
        let offline = full_mode_status_text(
            CredentialsSource::SavedFile,
            Some(&CredentialCheck::Unverified(
                "the API could not be reached".into(),
            )),
        );
        assert!(!offline.contains("Connected"), "{offline}");
        assert!(full_mode_status_text(
            CredentialsSource::SavedFile,
            Some(&CredentialCheck::Accepted)
        )
        .starts_with("Connected."));
    }

    #[tokio::test]
    async fn poll_without_a_flow_is_an_error_not_a_panic() {
        let result = tool(AccountToolMode::Limited).connect_poll().await.unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn inline_steps_without_a_signup_are_errors() {
        let t = tool(AccountToolMode::Limited);
        for action in [
            "signup_verify_email",
            "signup_request_sms_consent",
            "signup_confirm_sms_consent",
            "signup_verify_phone",
            "resend",
        ] {
            let result = t.execute(json!({"action": action, "code": "123456", "phone": "+15555550123", "user_response": "yes"})).await.unwrap();
            assert!(result.is_error, "{action}");
        }
        let unknown = t.execute(json!({"action": "explode"})).await.unwrap();
        assert!(unknown.is_error);
    }

    #[tokio::test]
    async fn missing_required_inputs_are_validation_errors() {
        let t = tool(AccountToolMode::Limited);
        assert!(
            matches!(t.signup_verify_email(&AccountInput { action: None, email: None, full_name: None, phone: None, code: None, user_response: None, channel: None, plan: None }).await, Ok(r) if r.is_error)
        );
    }

    #[test]
    fn signup_errors_never_echo_remote_secrets_and_are_errors() {
        let error = SignupApiError {
            status: 400,
            code: "account_exists".into(),
            message: "cbiq_fixture client-secret 112233".into(),
        };
        let result = tool(AccountToolMode::Limited).signup_failure("Rejected", error.into());
        assert!(result.is_error);
        let output = serde_json::to_string(&result).unwrap();
        for secret in ["cbiq_fixture", "client-secret", "112233"] {
            assert!(!output.contains(secret));
        }
        assert!(output.contains("connect_browser"));
    }

    #[test]
    fn negative_replies_never_send_a_text() {
        assert!(!has_sms_consent(""));
        assert!(!has_sms_consent("no"));
        assert!(!has_sms_consent("No, don't text me"));
        assert!(!has_sms_consent("stop"));
        assert!(!has_sms_consent("maybe"));
        assert!(!has_sms_consent("yes, but do not send anything"));
        assert!(has_sms_consent("yes"));
        assert!(has_sms_consent("Yes, that's fine"));
        assert!(has_sms_consent("ok go ahead"));
    }

    #[test]
    fn metadata_requires_confirmation_and_schema_lists_inline_inputs() {
        let t = tool(AccountToolMode::Full);
        assert!(t.metadata().annotations.requires_confirmation);
        assert_eq!(t.metadata().name, ACCOUNT_TOOL_NAME);
        let schema = t.input_schema();
        for field in [
            "action",
            "email",
            "phone",
            "code",
            "user_response",
            "channel",
        ] {
            assert!(schema["properties"][field].is_object(), "{field}");
        }
        assert!(!t.metadata().description.contains("cbiq_"));
    }

    #[test]
    fn client_metadata_never_includes_secrets() {
        let meta = client_metadata();
        let rendered = meta.to_string();
        assert!(meta.get("os").is_some());
        assert!(!rendered.contains("cbiq_"));
        assert!(meta.get("api_key").is_none());
    }

    /// HOME with a saved guest trial, for the duration of a test.
    struct GuestHome {
        _dir: tempfile::TempDir,
        home: Option<std::ffi::OsString>,
        api_key: Option<std::ffi::OsString>,
    }

    impl GuestHome {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = std::env::var_os("HOME");
            let api_key = std::env::var_os("CONTEXTSTREAM_API_KEY");
            std::env::set_var("HOME", dir.path());
            std::env::remove_var("CONTEXTSTREAM_API_KEY");
            let config_dir = dir.path().join(".contextstream");
            std::fs::create_dir_all(&config_dir).unwrap();
            std::fs::write(
                config_dir.join("credentials.json"),
                serde_json::to_string(&json!({
                    "api_key": "guest-key-secret",
                    "guest": {
                        "user_id": "u-1",
                        "access_token": "access-secret",
                        "refresh_token": "refresh-secret",
                        "allowance": 5000,
                        "max_projects": 1,
                        "free_monthly_credits": 10000
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            crate::guest_trial::invalidate_cache();
            Self {
                _dir: dir,
                home,
                api_key,
            }
        }
    }

    impl Drop for GuestHome {
        fn drop(&mut self) {
            match self.home.take() {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            if let Some(value) = self.api_key.take() {
                std::env::set_var("CONTEXTSTREAM_API_KEY", value);
            }
            crate::guest_trial::invalidate_cache();
        }
    }

    fn guest_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn offline_tool(mode: AccountToolMode) -> AccountTool {
        let config = Config {
            api_url: "http://127.0.0.1:9".to_string(),
            ..Config::default()
        };
        let mut tool = AccountTool::new(&config, mode);
        tool.inline = Arc::new(Mutex::new(None));
        tool
    }

    fn text_of(result: &ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|c| match c {
                mcp_types::tool::ContentItem::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn inline_signup_is_hidden_while_a_guest_trial_is_active() {
        let _lock = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _home = GuestHome::new();
        guest_runtime().block_on(async {
            for mode in [AccountToolMode::Limited, AccountToolMode::Full] {
                let t = offline_tool(mode);
                let refused = t
                    .execute(json!({"action": "signup_start", "email": "a@example.test"}))
                    .await
                    .unwrap();
                let text = text_of(&refused);
                assert!(text.contains("account(action=\"upgrade\")"), "{text}");
                assert!(!text.contains("verification code"), "{text}");

                let status = t.execute(json!({"action": "status"})).await.unwrap();
                let text = text_of(&status);
                assert!(text.starts_with("Guest trial"), "{text}");
                assert!(text.contains("10,000 credits a month"), "{text}");
                assert!(!text.contains("guest-key-secret") && !text.contains("access-secret"));
                let structured = status.structured_content.clone().unwrap_or_default();
                if !structured.is_null() {
                    assert_eq!(structured["inline_signup_available"], false);
                    assert_eq!(structured["routes"], json!(["upgrade"]));
                }
            }
        });
    }

    #[test]
    fn start_guest_during_a_trial_reports_it_instead_of_starting_another() {
        let _lock = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _home = GuestHome::new();
        guest_runtime().block_on(async {
            let result = offline_tool(AccountToolMode::Full)
                .execute(json!({"action": "start_guest"}))
                .await
                .unwrap();
            let text = text_of(&result);
            assert!(
                text.starts_with("A guest trial is already running"),
                "{text}"
            );
            assert!(text.contains("5,000 free credits"), "{text}");
            assert!(!text.contains('!'));
        });
    }

    #[test]
    fn upgrade_without_a_reachable_api_fails_softly() {
        let _lock = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _home = GuestHome::new();
        guest_runtime().block_on(async {
            let result = offline_tool(AccountToolMode::Full)
                .execute(json!({"action": "upgrade", "plan": "pro"}))
                .await
                .unwrap();
            assert!(result.is_error);
            let text = text_of(&result);
            assert!(text.contains("Nothing was lost"), "{text}");
            assert!(!text.contains("access-secret"));
        });
    }

    #[test]
    fn next_action_follows_the_stage_machine() {
        assert!(next_inline_action(&PendingStage::EmailSent).contains("signup_verify_email"));
        assert!(
            next_inline_action(&PendingStage::EmailVerified).contains("signup_request_sms_consent")
        );
        assert!(next_inline_action(&PendingStage::ConsentPending)
            .contains("signup_confirm_sms_consent"));
        assert!(next_inline_action(&PendingStage::SmsSent).contains("signup_verify_phone"));
        assert!(next_inline_action(&PendingStage::Finalized).contains("fetch_credentials"));
    }
}
