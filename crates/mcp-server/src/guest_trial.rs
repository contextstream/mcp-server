//! Guest trial inside the MCP: start one without a browser, keep the user
//! oriented while it runs, and turn its limits into a one-click upgrade that
//! keeps everything.
//!
//! The trial's API key is saved as the normal `api_key` in
//! `~/.contextstream/credentials.json`, so stdio, hosted MCP and hooks all
//! work unchanged. Beside it a private `guest` object holds the guest's
//! session tokens (needed to make the claim link) and the server's numbers.
//! A real sign-in with another key removes that object
//! (`setup::credentials`), and so does a finished promotion.
//!
//! What the agent is told follows one rule: one compact line at session start,
//! one line when a threshold is crossed (50%, 20%, 5%, used up; each at most
//! once, remembered in `~/.contextstream/guest-trial.json`), and a friendly
//! conversion result when a limit is hit. Never every turn.
//!
//! Secrets (API key, tokens, the claim link's fragment) are never logged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mcp_client::auth::{self as client_auth, GuestApiError, GuestStartParams};
use mcp_client::ContextStreamClient;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::setup::{
    contextstream_config_dir, read_saved_credentials, remove_guest_credentials,
    update_guest_credentials, write_guest_credentials,
};

/// Marker on every agent-facing guest notice.
pub const GUEST_NOTICE_MARKER: &str = "[GUEST_TRIAL]";
/// Marker on the result that replaces a refused call (credits or project limit).
pub const GUEST_LIMIT_MARKER: &str = "[GUEST_TRIAL_LIMIT]";

/// The guest's private session, stored as `guest` in `credentials.json`.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuestCredentials {
    pub user_id: String,
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub allowance: Option<i64>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub installation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_projects: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_monthly_credits: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// When the stored access token stops working (RFC 3339), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_expires_at: Option<String>,
}

impl std::fmt::Debug for GuestCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestCredentials")
            .field("user_id", &self.user_id)
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .field("allowance", &self.allowance)
            .field("started_at", &self.started_at)
            .field("max_projects", &self.max_projects)
            .field("free_monthly_credits", &self.free_monthly_credits)
            .finish()
    }
}

impl GuestCredentials {
    fn access_token_expired(&self) -> bool {
        self.access_expires_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at.with_timezone(&chrono::Utc) <= chrono::Utc::now())
    }
}

// ---------------------------------------------------------------------------
// Reading the trial
// ---------------------------------------------------------------------------

/// The saved guest trial, if the credentials file holds one with a key.
pub fn read_guest() -> Option<GuestCredentials> {
    let saved = read_saved_credentials().ok()?;
    saved
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())?;
    let guest = serde_json::from_value::<GuestCredentials>(saved.guest?).ok()?;
    (!guest.user_id.is_empty()).then_some(guest)
}

const ACTIVE_CACHE_TTL: Duration = Duration::from_secs(10);
static ACTIVE_CACHE: Mutex<Option<(Instant, Option<GuestCredentials>)>> = Mutex::new(None);

/// The guest trial this process is running on: saved, and its key is the key
/// in use (an editor config that supplies another key is not this trial).
/// Cached briefly; every write here invalidates it.
pub fn active_guest() -> Option<GuestCredentials> {
    if let Ok(cache) = ACTIVE_CACHE.lock() {
        if let Some((at, value)) = cache.as_ref() {
            if at.elapsed() < ACTIVE_CACHE_TTL {
                return value.clone();
            }
        }
    }
    let value = read_guest().filter(|_| {
        !matches!(
            crate::account_tool::detect_credentials_source(),
            crate::account_tool::CredentialsSource::EnvironmentOverride
        )
    });
    if let Ok(mut cache) = ACTIVE_CACHE.lock() {
        *cache = Some((Instant::now(), value.clone()));
    }
    value
}

/// Forget the cached trial (after any write to it).
pub fn invalidate_cache() {
    if let Ok(mut cache) = ACTIVE_CACHE.lock() {
        *cache = None;
    }
}

/// Whether tool results in this process get guest notices. Only the local
/// stdio server turns this on; the hosted gateway never reads local files.
static RESULT_NOTICES: AtomicBool = AtomicBool::new(false);

pub fn enable_result_notices() {
    RESULT_NOTICES.store(true, Ordering::SeqCst);
}

pub fn result_notices_enabled() -> bool {
    RESULT_NOTICES.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// Numbers and copy
// ---------------------------------------------------------------------------

/// `12345` → `12,345`.
pub fn format_credits(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if value < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// "10,000 credits a month", or "monthly credits" when the server did not say.
fn free_plan_phrase(guest: &GuestCredentials) -> String {
    match guest.free_monthly_credits {
        Some(credits) if credits > 0 => format!("{} credits a month", format_credits(credits)),
        _ => "monthly credits".to_string(),
    }
}

fn project_phrase(guest: &GuestCredentials) -> Option<String> {
    guest.max_projects.filter(|n| *n > 0).map(|n| {
        if n == 1 {
            "1 project".to_string()
        } else {
            format!("{n} projects")
        }
    })
}

/// Remaining credits in a `/credits/balance` answer (the headline
/// `credits.total_available`; a bare number is accepted too).
pub fn remaining_credits(balance: &Value) -> Option<i64> {
    let credits = balance.get("credits")?;
    if let Some(value) = credits.as_i64() {
        return Some(value);
    }
    ["total_available", "spendable"]
        .iter()
        .find_map(|key| credits.get(*key).and_then(Value::as_i64))
}

/// The plan name in a `/credits/balance` answer, lower case.
pub fn balance_plan_name(balance: &Value) -> Option<String> {
    balance
        .pointer("/plan/name")
        .and_then(Value::as_str)
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
}

/// What `init` (or the first tool result of a session) carries: one compact
/// line plus how often to mention it.
pub fn session_line(guest: &GuestCredentials, remaining: Option<i64>) -> String {
    let credits = match (remaining, guest.allowance) {
        (Some(left), Some(allowance)) => format!(
            "{} of {} credits left",
            format_credits(left.max(0)),
            format_credits(allowance)
        ),
        (Some(left), None) => format!("{} credits left", format_credits(left.max(0))),
        (None, Some(allowance)) => format!("{} free credits to start", format_credits(allowance)),
        (None, None) => "free trial credits".to_string(),
    };
    let projects = project_phrase(guest)
        .map(|p| format!(", {p}"))
        .unwrap_or_default();
    format!(
        "{GUEST_NOTICE_MARKER} Guest trial: {credits}{projects}. A free account keeps all of this \
         work and adds {free}: account(action=\"upgrade\").\n\
         Mention this to the user once, now, in one short line. After that, bring up the upgrade \
         only when a {GUEST_NOTICE_MARKER} notice appears, a limit is reached, or they ask.",
        free = free_plan_phrase(guest),
    )
}

/// The thresholds a trial announces, in order of severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Threshold {
    /// 50% left.
    Half,
    /// 20% left.
    Fifth,
    /// 5% left.
    Twentieth,
    /// Nothing left.
    Exhausted,
}

const ALL_THRESHOLDS: [Threshold; 4] = [
    Threshold::Half,
    Threshold::Fifth,
    Threshold::Twentieth,
    Threshold::Exhausted,
];

/// The most severe threshold `remaining` of `allowance` has crossed.
pub fn crossed_threshold(remaining: i64, allowance: i64) -> Option<Threshold> {
    if allowance <= 0 {
        return None;
    }
    let remaining = i128::from(remaining);
    let allowance = i128::from(allowance);
    if remaining <= 0 {
        Some(Threshold::Exhausted)
    } else if remaining * 100 <= allowance * 5 {
        Some(Threshold::Twentieth)
    } else if remaining * 100 <= allowance * 20 {
        Some(Threshold::Fifth)
    } else if remaining * 100 <= allowance * 50 {
        Some(Threshold::Half)
    } else {
        None
    }
}

/// The threshold to announce now, if one was crossed and not announced yet.
pub fn next_announcement(
    remaining: i64,
    allowance: i64,
    announced: &[Threshold],
) -> Option<Threshold> {
    crossed_threshold(remaining, allowance).filter(|threshold| !announced.contains(threshold))
}

/// Record `threshold` and every milder one as announced: a jump from 60% to
/// 3% says one thing, not three.
pub fn mark_announced(announced: &mut Vec<Threshold>, threshold: Threshold) {
    for candidate in ALL_THRESHOLDS {
        if candidate <= threshold && !announced.contains(&candidate) {
            announced.push(candidate);
        }
    }
    announced.sort();
}

/// The one line appended to a tool result when `threshold` is crossed.
pub fn threshold_line(threshold: Threshold, guest: &GuestCredentials, remaining: i64) -> String {
    let free = free_plan_phrase(guest);
    let left = format_credits(remaining.max(0));
    let of = guest
        .allowance
        .map(|allowance| format!(" of {}", format_credits(allowance)))
        .unwrap_or_default();
    match threshold {
        Threshold::Half => format!(
            "{GUEST_NOTICE_MARKER} About half of the guest trial's credits are used ({left}{of} left). \
             Tell the user once, in one short sentence, that a free account keeps everything and adds \
             {free} (account(action=\"upgrade\") makes the link). Do not repeat it."
        ),
        Threshold::Fifth => format!(
            "{GUEST_NOTICE_MARKER} {left}{of} guest credits left. Tell the user once, briefly, that a \
             free account keeps all of their work and adds {free}; account(action=\"upgrade\") makes \
             the link. Do not repeat it."
        ),
        Threshold::Twentieth => format!(
            "{GUEST_NOTICE_MARKER} The guest trial is almost used up ({left} credits left). Tell the \
             user now, briefly: a free account keeps everything and adds {free}, and Pro is there if \
             they need more. Offer to make the link with account(action=\"upgrade\")."
        ),
        Threshold::Exhausted => format!(
            "{GUEST_NOTICE_MARKER} The guest trial's credits are used up. Tell the user their work is \
             kept, and offer a free account ({free}) or Pro; account(action=\"upgrade\") makes the link."
        ),
    }
}

/// The line after the trial became an account (seen on the balance).
pub fn promoted_line(plan: &str) -> String {
    format!(
        "{GUEST_NOTICE_MARKER} The guest trial is now a {plan} account. Everything from the trial \
         was kept and nothing needs reconnecting. If it fits the conversation, tell the user once."
    )
}

// ---------------------------------------------------------------------------
// Persisted threshold state (~/.contextstream/guest-trial.json)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrialState {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub announced: Vec<Threshold>,
    #[serde(default)]
    pub last_remaining: Option<i64>,
    #[serde(default)]
    pub last_checked_at: Option<String>,
}

pub fn trial_state_path() -> std::path::PathBuf {
    contextstream_config_dir().join("guest-trial.json")
}

/// The state for `user_id` (a state left by another trial starts fresh).
pub fn read_trial_state_at(path: &std::path::Path, user_id: &str) -> TrialState {
    let state = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<TrialState>(&text).ok())
        .unwrap_or_default();
    if state.user_id.as_deref() == Some(user_id) {
        state
    } else {
        TrialState {
            user_id: Some(user_id.to_string()),
            ..TrialState::default()
        }
    }
}

pub fn write_trial_state_at(path: &std::path::Path, state: &TrialState) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let loaded =
        crate::setup::safe_edit::read_for_edit(path, crate::setup::safe_edit::JsonDialect::Strict)?;
    crate::setup::safe_edit::commit_private(path, &loaded, &serde_json::to_value(state)?, &[])?;
    Ok(())
}

fn update_trial_state(user_id: &str, change: impl FnOnce(&mut TrialState)) {
    let path = trial_state_path();
    let mut state = read_trial_state_at(&path, user_id);
    change(&mut state);
    if let Err(error) = write_trial_state_at(&path, &state) {
        tracing::debug!(%error, "could not save the guest trial state");
    }
}

// ---------------------------------------------------------------------------
// Starting a trial
// ---------------------------------------------------------------------------

/// Where a guest start came from (the server records it as signup source).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestSource {
    /// `contextstream-mcp setup` (wizard or `--yes --guest`).
    Installer,
    /// `account(action="start_guest")` in an editor.
    Tool,
}

impl GuestSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Installer => "mcp_installer",
            Self::Tool => "mcp_tool",
        }
    }
}

/// Why a guest trial did not start, in plain words. `code` is stable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestStartFailure {
    pub code: String,
    pub message: String,
}

/// The plain-language reason for a guest start failure code.
pub fn guest_failure_message(code: &str) -> &'static str {
    match code {
        "guest_trial_used" => {
            "A guest trial has already been used on this computer, so a new one can't start. \
             Creating a free account takes about a minute in the browser."
        }
        "guest_limit" => {
            "Too many guest trials started from this network recently, so a new one can't start \
             right now. You can create a free account or sign in instead, or try again later."
        }
        "mcp_guest_disabled" | client_auth::GUEST_UNAVAILABLE_CODE => {
            "Guest trials aren't available right now. You can create a free account or sign in \
             instead; it takes about a minute in the browser."
        }
        "guest_challenge_invalid"
        | "guest_challenge_expired"
        | "guest_challenge_used"
        | "guest_challenge_unsolved" => {
            "The guest trial couldn't be verified this time. Try again in a moment, or create a \
             free account or sign in instead."
        }
        "network" => {
            "ContextStream couldn't be reached, so the guest trial didn't start. Check the \
             connection and try again, or sign in once you're online."
        }
        "save_failed" => {
            "The guest trial started, but its sign-in couldn't be saved on this computer. Check \
             that ~/.contextstream is writable, then try again."
        }
        _ => {
            "The guest trial couldn't start right now. Try again in a moment, or create a free \
             account or sign in instead."
        }
    }
}

/// Map a client error to a failure code (never echoing server text).
pub fn guest_failure_code(error: &anyhow::Error) -> String {
    if let Some(api) = error.downcast_ref::<GuestApiError>() {
        return match api.code.as_str() {
            code if client_auth::GUEST_ERROR_CODES.contains(&code) => code.to_string(),
            client_auth::GUEST_UNAVAILABLE_CODE => client_auth::GUEST_UNAVAILABLE_CODE.to_string(),
            "guest_challenge_unsolved" => "guest_challenge_unsolved".to_string(),
            _ if api.status == 429 => "guest_limit".to_string(),
            _ => "error".to_string(),
        };
    }
    if error
        .chain()
        .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some())
    {
        return "network".to_string();
    }
    "error".to_string()
}

fn failure(code: impl Into<String>) -> GuestStartFailure {
    let code = code.into();
    GuestStartFailure {
        message: guest_failure_message(&code).to_string(),
        code,
    }
}

fn installation_id() -> String {
    mcp_client::activation::ensure_installation_id()
        .map(|id| id.to_string())
        .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string())
}

/// What a guest start says about the client: OS, architecture, version and the
/// editor. Never the hostname: an anonymous trial needs no machine name, and the
/// API names the guest key after the OS instead (docs/data-handling.md).
fn guest_client_metadata() -> Value {
    let mut client = crate::account_tool::client_metadata();
    if let Some(object) = client.as_object_mut() {
        object.remove("hostname");
    }
    if let Some(editor) = std::env::var("CONTEXTSTREAM_CLIENT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(mcp_tools::client_identity::current_client_name)
    {
        client["editor"] = json!(editor);
    }
    client
}

/// The `api_url` to save beside the key: only when it is not the default.
fn api_url_override(api: &str) -> Option<String> {
    let api = api.trim_end_matches('/');
    (!api.is_empty() && api != mcp_types::config::DEFAULT_API_URL.trim_end_matches('/'))
        .then(|| api.to_string())
}

/// Start a guest trial against `api` and save it. Takes about a second: a
/// challenge, a parallel proof-of-work, and the start call.
pub async fn start(api: &str, source: GuestSource) -> Result<GuestCredentials, GuestStartFailure> {
    let installation_id = installation_id();
    let params = GuestStartParams {
        installation_id: installation_id.clone(),
        source: source.as_str().to_string(),
        client: guest_client_metadata(),
    };
    let response = match tokio::time::timeout(
        Duration::from_secs(45),
        client_auth::start_guest_trial(api, &params),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            let code = guest_failure_code(&error);
            tracing::info!(code = %code, "guest trial did not start");
            return Err(failure(code));
        }
        Err(_) => return Err(failure("network")),
    };
    let Some(user_id) = response.user_id() else {
        return Err(failure("error"));
    };
    let access_expires_at = response
        .expires_in
        .filter(|seconds| *seconds > 0)
        .map(|seconds| (chrono::Utc::now() + chrono::Duration::seconds(seconds)).to_rfc3339());
    let guest = GuestCredentials {
        user_id,
        access_token: response.access_token.clone(),
        refresh_token: response.refresh_token.clone(),
        allowance: response.trial.allowance,
        started_at: Some(chrono::Utc::now().to_rfc3339()),
        installation_id: Some(installation_id),
        max_projects: response.trial.max_projects,
        free_monthly_credits: response.trial.free_monthly_credits,
        workspace_id: response.workspace_id.clone(),
        access_expires_at,
    };
    let value = serde_json::to_value(&guest).map_err(|_| failure("save_failed"))?;
    let override_url = api_url_override(api);
    write_guest_credentials(&response.api_key, override_url.as_deref(), &value)
        .map_err(|_| failure("save_failed"))?;
    invalidate_cache();
    reset_monitor();
    // The start result already told the user where the trial stands.
    if let Ok(mut monitor) = MONITOR.lock() {
        monitor.session_line_shown = true;
    }
    update_trial_state(&guest.user_id, |state| {
        state.last_remaining = guest.allowance;
        state.last_checked_at = Some(chrono::Utc::now().to_rfc3339());
    });
    tracing::info!("guest trial started");
    Ok(guest)
}

// ---------------------------------------------------------------------------
// Upgrade (claim link)
// ---------------------------------------------------------------------------

/// Which plan the claim link continues to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Free,
    Pro,
}

impl Intent {
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()) {
            Some(value) if value == "pro" => Self::Pro,
            _ => Self::Free,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Pro => "pro",
        }
    }
}

/// A claim link. `url` holds a one-time secret: shown, never logged.
#[derive(Clone)]
pub struct UpgradeLink {
    pub url: String,
    pub expires_in: u64,
    pub intent: Intent,
}

impl std::fmt::Debug for UpgradeLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpgradeLink")
            .field("url", &"[redacted]")
            .field("expires_in", &self.expires_in)
            .field("intent", &self.intent)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum UpgradeOutcome {
    Link(UpgradeLink),
    /// The trial already became an account; the guest session was removed.
    AlreadyAccount,
    /// No guest trial is saved here.
    NoGuest,
    /// The trial's session expired and could not be renewed.
    SessionExpired,
    /// The API could not be reached or refused for another reason.
    Failed,
}

/// Claim links reused by limit results for a short while, so an agent that
/// hits the limit repeatedly does not mint a link every time.
const LIMIT_LINK_REUSE: Duration = Duration::from_secs(120);
static LIMIT_LINK: Mutex<Option<(Instant, UpgradeLink)>> = Mutex::new(None);

fn is_unauthorized(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<GuestApiError>()
        .is_some_and(|api| api.status == 401)
}

fn api_code(error: &anyhow::Error) -> Option<&str> {
    error
        .downcast_ref::<GuestApiError>()
        .map(|api| api.code.as_str())
}

async fn refresh_guest(api: &str, guest: &mut GuestCredentials) -> Result<(), bool> {
    match client_auth::refresh_access_token(api, &guest.refresh_token).await {
        Ok(tokens) => {
            guest.access_token = tokens.access_token;
            if let Some(refresh) = tokens.refresh_token.filter(|t| !t.is_empty()) {
                guest.refresh_token = refresh;
            }
            guest.access_expires_at = tokens
                .expires_in
                .filter(|s| *s > 0)
                .map(|s| (chrono::Utc::now() + chrono::Duration::seconds(s)).to_rfc3339());
            if let Ok(value) = serde_json::to_value(&*guest) {
                let _ = update_guest_credentials(&value);
            }
            invalidate_cache();
            Ok(())
        }
        // `true`: the refresh token itself was refused.
        Err(error) => Err(is_unauthorized(&error)
            || matches!(api_code(&error), Some(code) if code.contains("expired"))),
    }
}

/// Mark the trial as an account: drop the guest session, keep the key.
pub fn finish_promotion() {
    let _ = remove_guest_credentials();
    invalidate_cache();
    reset_monitor();
}

/// Make a claim link for the saved trial, renewing its session when the
/// access token expired or was refused.
pub async fn create_upgrade_link(api: &str, intent: Intent) -> UpgradeOutcome {
    let Some(mut guest) = read_guest() else {
        return UpgradeOutcome::NoGuest;
    };
    let mut refreshed = false;
    if guest.access_token_expired() {
        match refresh_guest(api, &mut guest).await {
            Ok(()) => refreshed = true,
            Err(true) => return UpgradeOutcome::SessionExpired,
            Err(false) => return UpgradeOutcome::Failed,
        }
    }
    loop {
        match client_auth::create_guest_handoff(api, &guest.access_token, intent.as_str()).await {
            Ok(handoff) => {
                return UpgradeOutcome::Link(UpgradeLink {
                    url: handoff.url,
                    expires_in: handoff.expires_in,
                    intent,
                })
            }
            Err(error) if api_code(&error) == Some("already_account") => {
                finish_promotion();
                return UpgradeOutcome::AlreadyAccount;
            }
            Err(error) if is_unauthorized(&error) && !refreshed => {
                match refresh_guest(api, &mut guest).await {
                    Ok(()) => refreshed = true,
                    Err(true) => return UpgradeOutcome::SessionExpired,
                    Err(false) => return UpgradeOutcome::Failed,
                }
            }
            Err(error) if is_unauthorized(&error) => return UpgradeOutcome::SessionExpired,
            Err(_) => return UpgradeOutcome::Failed,
        }
    }
}

/// A free-plan link for a limit result: reused for two minutes, bounded wait.
async fn limit_link(api: &str) -> Option<UpgradeLink> {
    if let Ok(cache) = LIMIT_LINK.lock() {
        if let Some((at, link)) = cache.as_ref() {
            if at.elapsed() < LIMIT_LINK_REUSE {
                return Some(link.clone());
            }
        }
    }
    match tokio::time::timeout(
        Duration::from_secs(5),
        create_upgrade_link(api, Intent::Free),
    )
    .await
    {
        Ok(UpgradeOutcome::Link(link)) => {
            if let Ok(mut cache) = LIMIT_LINK.lock() {
                *cache = Some((Instant::now(), link.clone()));
            }
            Some(link)
        }
        _ => None,
    }
}

/// The agent-facing text for a fresh claim link.
pub fn upgrade_link_text(link: &UpgradeLink, browser_opened: bool) -> String {
    let minutes = (link.expires_in / 60).max(1);
    let plan = match link.intent {
        Intent::Free => "a free account",
        Intent::Pro => "Pro",
    };
    let opened = if browser_opened {
        "The page is already open in the user's browser. "
    } else {
        ""
    };
    let after = match link.intent {
        Intent::Free => "they create their free account in the browser",
        Intent::Pro => "they create their account and check out Pro in the browser",
    };
    format!(
        "Here is the link to keep the trial work as {plan}:\n\n{url}\n\n{opened}Show the user this \
         link exactly as it is; it works once and expires in {minutes} minutes. What happens next: \
         {after}. Their workspace, project, memory and decisions stay as they are, and this editor \
         keeps working with nothing to reinstall or reconnect. Afterwards account(action=\"status\") \
         confirms the switch.",
        url = link.url,
    )
}

// ---------------------------------------------------------------------------
// Limits: out of credits, project limit
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    OutOfCredits,
    ProjectLimit,
}

/// The limit a refused call's message describes, if any.
pub fn limit_kind_from_text(text: &str) -> Option<LimitKind> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("[credits_exhausted]")
        || lower.contains("insufficient_credits")
        || lower.contains("run out of credits")
        || lower.contains("insufficient credits")
    {
        Some(LimitKind::OutOfCredits)
    } else if lower.contains("project limit") {
        Some(LimitKind::ProjectLimit)
    } else {
        None
    }
}

/// The limit an error describes, if any.
pub fn limit_kind_from_error(error: &mcp_types::Error) -> Option<LimitKind> {
    match error {
        mcp_types::Error::InsufficientCredits { .. } => Some(LimitKind::OutOfCredits),
        mcp_types::Error::Http {
            status: 402,
            message,
            ..
        } if !message.contains("PAYMENT_REQUIRED") => Some(LimitKind::OutOfCredits),
        mcp_types::Error::Http {
            status: 403,
            message,
            ..
        } if message.to_ascii_lowercase().contains("project limit") => {
            Some(LimitKind::ProjectLimit)
        }
        _ => None,
    }
}

/// The friendly result that replaces a refused call during a guest trial.
pub fn limit_result_text(
    kind: LimitKind,
    guest: &GuestCredentials,
    link: Option<&UpgradeLink>,
) -> String {
    let free = free_plan_phrase(guest);
    let head = match kind {
        LimitKind::OutOfCredits => {
            let all = guest
                .allowance
                .map(|a| format!("all {} of its free credits", format_credits(a)))
                .unwrap_or_else(|| "all of its free credits".to_string());
            format!(
                "{GUEST_LIMIT_MARKER} The guest trial has used {all}, so this step did not run. \
                 Everything from the trial is kept: the workspace, project, memory and decisions."
            )
        }
        LimitKind::ProjectLimit => {
            let included = project_phrase(guest)
                .map(|p| format!("includes {p}"))
                .unwrap_or_else(|| "has a project limit".to_string());
            format!(
                "{GUEST_LIMIT_MARKER} The guest trial {included}, so a new project was not created. \
                 The existing project and everything in it are kept."
            )
        }
    };
    let options = match kind {
        LimitKind::OutOfCredits => format!(
            "Tell the user this plainly, once, and offer the two ways to continue, then wait for \
             their choice:\n- Free account: {free}, keeps everything, nothing to reinstall.\n- Pro: \
             more credits and features, also keeps everything."
        ),
        LimitKind::ProjectLimit => format!(
            "Tell the user this plainly, once. A free account ({free}) allows more projects and \
             keeps everything; Pro allows more again. Offer the upgrade, then wait for their choice."
        ),
    };
    let next = match link {
        Some(link) => format!(
            "A link for the free account is ready (it works once, for {} minutes):\n{}\nShow it \
             exactly as it is if they choose the free account. For Pro, call \
             account(action=\"upgrade\", plan=\"pro\").",
            (link.expires_in / 60).max(1),
            link.url
        ),
        None => "When they choose, call account(action=\"upgrade\") for the free account or \
                 account(action=\"upgrade\", plan=\"pro\") for Pro, and show them the link it returns."
            .to_string(),
    };
    format!("{head}\n\n{options}\n\n{next}")
}

/// The JSON-RPC tool result payload for a limit during a guest trial. Text
/// only: a structured part could clash with a tool's declared output schema.
pub fn limit_payload(
    kind: LimitKind,
    guest: &GuestCredentials,
    link: Option<&UpgradeLink>,
) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": limit_result_text(kind, guest, link),
        }],
        "isError": true,
    })
}

/// [`limit_payload`] with a free-plan link made on the spot (bounded), and
/// the "used up" threshold recorded as told.
async fn limit_result_payload(kind: LimitKind, guest: &GuestCredentials, api: &str) -> Value {
    let link = limit_link(api).await;
    if kind == LimitKind::OutOfCredits {
        update_trial_state(&guest.user_id, |state| {
            mark_announced(&mut state.announced, Threshold::Exhausted);
        });
    }
    limit_payload(kind, guest, link.as_ref())
}

// ---------------------------------------------------------------------------
// Tool-result notices (stdio)
// ---------------------------------------------------------------------------

/// How often the balance is re-read for thresholds, at most.
const BALANCE_REFRESH_EVERY: Duration = Duration::from_secs(45);
const BALANCE_TIMEOUT: Duration = Duration::from_secs(3);
/// How long `init` waits for the balance for its session line.
const SESSION_LINE_WAIT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
enum PendingNotice {
    Threshold(Threshold, String),
    Promoted(String),
}

#[derive(Debug, Default)]
struct Monitor {
    refreshed_at: Option<Instant>,
    refreshing: bool,
    remaining: Option<i64>,
    pending: Option<PendingNotice>,
    session_line_shown: bool,
}

static MONITOR: Mutex<Monitor> = Mutex::new(Monitor {
    refreshed_at: None,
    refreshing: false,
    remaining: None,
    pending: None,
    session_line_shown: false,
});

fn reset_monitor() {
    if let Ok(mut monitor) = MONITOR.lock() {
        *monitor = Monitor::default();
    }
}

async fn fetch_balance(client: &ContextStreamClient) -> Option<Value> {
    tokio::time::timeout(BALANCE_TIMEOUT, client.get::<Value>("/credits/balance"))
        .await
        .ok()?
        .ok()
}

/// Apply a fresh balance: remember it, queue a threshold or promotion notice.
fn apply_balance(guest: &GuestCredentials, balance: &Value) {
    let plan = balance_plan_name(balance);
    if let Some(plan) = plan.as_deref().filter(|plan| *plan != "guest") {
        finish_promotion();
        if let Ok(mut monitor) = MONITOR.lock() {
            monitor.pending = Some(PendingNotice::Promoted(promoted_line(plan)));
        }
        return;
    }
    let Some(remaining) = remaining_credits(balance) else {
        return;
    };
    let state = read_trial_state_at(&trial_state_path(), &guest.user_id);
    let notice = guest.allowance.and_then(|allowance| {
        next_announcement(remaining, allowance, &state.announced)
            .map(|t| PendingNotice::Threshold(t, threshold_line(t, guest, remaining)))
    });
    update_trial_state(&guest.user_id, |state| {
        state.last_remaining = Some(remaining);
        state.last_checked_at = Some(chrono::Utc::now().to_rfc3339());
    });
    if let Ok(mut monitor) = MONITOR.lock() {
        monitor.remaining = Some(remaining);
        monitor.refreshed_at = Some(Instant::now());
        if notice.is_some() {
            monitor.pending = notice;
        }
    }
}

fn spawn_refresh(client: &ContextStreamClient, guest: GuestCredentials) {
    {
        let Ok(mut monitor) = MONITOR.lock() else {
            return;
        };
        let due = monitor
            .refreshed_at
            .is_none_or(|at| at.elapsed() >= BALANCE_REFRESH_EVERY);
        if !due || monitor.refreshing {
            return;
        }
        monitor.refreshing = true;
    }
    let client = client.clone();
    tokio::spawn(async move {
        let balance = fetch_balance(&client).await;
        if let Some(balance) = balance.as_ref() {
            apply_balance(&guest, balance);
        }
        if let Ok(mut monitor) = MONITOR.lock() {
            monitor.refreshing = false;
            if balance.is_none() {
                // Try again after the usual pause, not on the next call.
                monitor.refreshed_at = Some(Instant::now());
            }
        }
    });
}

fn take_pending(guest: &GuestCredentials) -> Option<String> {
    let pending = MONITOR.lock().ok()?.pending.take()?;
    match pending {
        PendingNotice::Threshold(threshold, line) => {
            update_trial_state(&guest.user_id, |state| {
                mark_announced(&mut state.announced, threshold)
            });
            Some(line)
        }
        PendingNotice::Promoted(line) => Some(line),
    }
}

fn append_text(payload: &mut Value, text: String) {
    if let Some(content) = payload.get_mut("content").and_then(Value::as_array_mut) {
        content.push(json!({ "type": "text", "text": text }));
    }
}

fn payload_text(payload: &Value) -> String {
    payload
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// After a successful tool call during a guest trial: turn a refused result
/// into the conversion result, or append at most one notice (the session line
/// once, then a threshold or promotion line when one is due). Cheap: a cached
/// file read, and a balance read in the background at most every 45 s.
pub async fn decorate_tool_result(
    client: &ContextStreamClient,
    api: &str,
    tool_name: &str,
    payload: &mut Value,
) {
    if !result_notices_enabled() || tool_name == crate::account_tool::ACCOUNT_TOOL_NAME {
        return;
    }
    let Some(guest) = active_guest() else {
        return;
    };
    if payload.get("isError").and_then(Value::as_bool) == Some(true) {
        if let Some(kind) = limit_kind_from_text(&payload_text(payload)) {
            let mut replacement = limit_result_payload(kind, &guest, api).await;
            for key in ["title", "_meta"] {
                if let Some(value) = payload.get(key) {
                    replacement[key] = value.clone();
                }
            }
            *payload = replacement;
            return;
        }
    }
    let show_session_line = MONITOR
        .lock()
        .map(|monitor| !monitor.session_line_shown)
        .unwrap_or(false);
    if show_session_line {
        if let Ok(mut monitor) = MONITOR.lock() {
            monitor.session_line_shown = true;
        }
        let remaining = match tokio::time::timeout(SESSION_LINE_WAIT, fetch_balance(client)).await {
            Ok(Some(balance)) => {
                if balance_plan_name(&balance).is_some_and(|plan| plan != "guest") {
                    apply_balance(&guest, &balance);
                    if let Some(line) = take_pending(&guest) {
                        append_text(payload, line);
                    }
                    return;
                }
                let remaining = remaining_credits(&balance);
                if let (Some(left), Some(allowance)) = (remaining, guest.allowance) {
                    // The session line already says where the trial stands.
                    if let Some(threshold) = crossed_threshold(left, allowance) {
                        update_trial_state(&guest.user_id, |state| {
                            mark_announced(&mut state.announced, threshold);
                            state.last_remaining = Some(left);
                        });
                    }
                }
                if let Ok(mut monitor) = MONITOR.lock() {
                    monitor.remaining = remaining;
                    monitor.refreshed_at = Some(Instant::now());
                }
                remaining
            }
            _ => None,
        };
        append_text(payload, session_line(&guest, remaining));
        return;
    }
    if let Some(line) = take_pending(&guest) {
        append_text(payload, line);
    }
    spawn_refresh(client, guest);
}

/// After a failed tool call during a guest trial: the conversion result for
/// a credit or project limit, if that is what the error is.
pub async fn limit_result_for_error(error: &mcp_types::Error, api: &str) -> Option<Value> {
    if !result_notices_enabled() {
        return None;
    }
    let kind = limit_kind_from_error(error)?;
    let guest = active_guest()?;
    Some(limit_result_payload(kind, &guest, api).await)
}

// ---------------------------------------------------------------------------
// SessionStart hook line (any transport, including hosted MCP)
// ---------------------------------------------------------------------------

/// One compact line for the SessionStart hook when this machine runs a guest
/// trial with `api_key`. Bounded and failure-tolerant: no line on any error.
pub async fn session_start_hook_line(api_url: &str, api_key: &str) -> Option<String> {
    let guest = read_guest()?;
    let saved_key = read_saved_credentials().ok()?.api_key?;
    if saved_key.trim() != api_key.trim() || api_key.trim().is_empty() {
        return None;
    }
    let balance = async {
        let response = mcp_client::http::client_builder()
            .timeout(SESSION_LINE_WAIT)
            .build()
            .ok()?
            .get(format!(
                "{}/api/v1/credits/balance",
                api_url.trim_end_matches('/')
            ))
            .header("X-API-Key", api_key)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let value: Value = response.json().await.ok()?;
        Some(match value.get("data") {
            Some(data) if data.is_object() => data.clone(),
            _ => value,
        })
    }
    .await;
    if let Some(balance) = balance.as_ref() {
        if balance_plan_name(balance).is_some_and(|plan| plan != "guest") {
            finish_promotion();
            return None;
        }
    }
    Some(hook_line(
        &guest,
        balance.as_ref().and_then(remaining_credits),
    ))
}

/// The SessionStart line: the agent may not have the `account` tool (hosted
/// MCP), so the upgrade route is the CLI.
pub fn hook_line(guest: &GuestCredentials, remaining: Option<i64>) -> String {
    let credits = match (remaining, guest.allowance) {
        (Some(left), _) if left <= 0 => "the free credits are used up".to_string(),
        (Some(left), Some(allowance)) => format!(
            "{} of {} credits left",
            format_credits(left),
            format_credits(allowance)
        ),
        (Some(left), None) => format!("{} credits left", format_credits(left)),
        (None, Some(allowance)) => format!("{} free credits to start", format_credits(allowance)),
        (None, None) => "free trial credits".to_string(),
    };
    format!(
        "{GUEST_NOTICE_MARKER} ContextStream guest trial: {credits}. A free account keeps all of this \
         work and adds {free}. Mention this once at the start of the session, in one short line, and \
         not again unless a limit is reached or the user asks. To upgrade, run \
         `contextstream-mcp upgrade` (add `--pro` for Pro) and show the user the link it prints.",
        free = free_plan_phrase(guest),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guest_start_never_sends_the_hostname() {
        let client = guest_client_metadata();
        assert!(client.get("hostname").is_none(), "{client}");
        assert!(client.get("os").is_some(), "{client}");
    }

    fn guest() -> GuestCredentials {
        GuestCredentials {
            user_id: "u-1".into(),
            access_token: "access-secret".into(),
            refresh_token: "refresh-secret".into(),
            allowance: Some(5000),
            started_at: None,
            installation_id: None,
            max_projects: Some(1),
            free_monthly_credits: Some(10_000),
            workspace_id: None,
            access_expires_at: None,
        }
    }

    fn assert_house_style(text: &str) {
        assert!(!text.contains('!'), "no exclamation marks: {text}");
        assert!(!text.contains('\u{2014}'), "no em dashes: {text}");
        assert!(text.is_ascii(), "plain text, no emoji: {text}");
    }

    #[test]
    fn credits_are_formatted_with_separators() {
        assert_eq!(format_credits(0), "0");
        assert_eq!(format_credits(999), "999");
        assert_eq!(format_credits(5000), "5,000");
        assert_eq!(format_credits(10_000), "10,000");
        assert_eq!(format_credits(1_234_567), "1,234,567");
        assert_eq!(format_credits(-1500), "-1,500");
    }

    #[test]
    fn thresholds_cross_at_half_fifth_twentieth_and_zero() {
        assert_eq!(crossed_threshold(5000, 5000), None);
        assert_eq!(crossed_threshold(2501, 5000), None);
        assert_eq!(crossed_threshold(2500, 5000), Some(Threshold::Half));
        assert_eq!(crossed_threshold(1000, 5000), Some(Threshold::Fifth));
        assert_eq!(crossed_threshold(250, 5000), Some(Threshold::Twentieth));
        assert_eq!(crossed_threshold(1, 5000), Some(Threshold::Twentieth));
        assert_eq!(crossed_threshold(0, 5000), Some(Threshold::Exhausted));
        assert_eq!(crossed_threshold(-3, 5000), Some(Threshold::Exhausted));
        assert_eq!(crossed_threshold(10, 0), None);
    }

    #[test]
    fn each_threshold_is_announced_at_most_once() {
        let mut announced = Vec::new();
        assert_eq!(next_announcement(4000, 5000, &announced), None);
        let first = next_announcement(2400, 5000, &announced).unwrap();
        assert_eq!(first, Threshold::Half);
        mark_announced(&mut announced, first);
        assert_eq!(next_announcement(2300, 5000, &announced), None);
        assert_eq!(next_announcement(1100, 5000, &announced), None);
        // A jump past several thresholds says one thing and covers the rest.
        let jump = next_announcement(100, 5000, &announced).unwrap();
        assert_eq!(jump, Threshold::Twentieth);
        mark_announced(&mut announced, jump);
        assert_eq!(
            announced,
            vec![Threshold::Half, Threshold::Fifth, Threshold::Twentieth]
        );
        assert_eq!(next_announcement(50, 5000, &announced), None);
        assert_eq!(
            next_announcement(0, 5000, &announced),
            Some(Threshold::Exhausted)
        );
    }

    #[test]
    fn trial_state_persists_and_resets_for_another_trial() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guest-trial.json");
        let mut state = read_trial_state_at(&path, "u-1");
        assert!(state.announced.is_empty());
        mark_announced(&mut state.announced, Threshold::Fifth);
        state.last_remaining = Some(900);
        write_trial_state_at(&path, &state).unwrap();
        let again = read_trial_state_at(&path, "u-1");
        assert_eq!(again.announced, vec![Threshold::Half, Threshold::Fifth]);
        assert_eq!(again.last_remaining, Some(900));
        let other = read_trial_state_at(&path, "u-2");
        assert!(other.announced.is_empty());
        assert_eq!(other.user_id.as_deref(), Some("u-2"));
    }

    #[test]
    fn balance_numbers_come_from_the_server() {
        let balance = json!({
            "plan": {"name": "Guest"},
            "credits": {"total_available": 3200, "spendable": 3100}
        });
        assert_eq!(remaining_credits(&balance), Some(3200));
        assert_eq!(balance_plan_name(&balance).as_deref(), Some("guest"));
        assert_eq!(remaining_credits(&json!({"credits": 12})), Some(12));
        assert_eq!(remaining_credits(&json!({})), None);
    }

    #[test]
    fn copy_follows_the_house_style_and_never_leaks_tokens() {
        let g = guest();
        let mut texts = vec![
            session_line(&g, Some(4200)),
            session_line(&g, None),
            hook_line(&g, Some(0)),
            hook_line(&g, Some(1200)),
            promoted_line("free"),
            limit_result_text(LimitKind::OutOfCredits, &g, None),
            limit_result_text(LimitKind::ProjectLimit, &g, None),
        ];
        for threshold in ALL_THRESHOLDS {
            texts.push(threshold_line(threshold, &g, 100));
        }
        for code in [
            "guest_trial_used",
            "guest_limit",
            "mcp_guest_disabled",
            "guest_unavailable",
            "guest_challenge_expired",
            "network",
            "save_failed",
            "anything",
        ] {
            texts.push(guest_failure_message(code).to_string());
        }
        for text in &texts {
            assert_house_style(text);
            assert!(!text.contains("access-secret") && !text.contains("refresh-secret"));
        }
        assert!(session_line(&g, Some(4200)).contains("4,200 of 5,000 credits left"));
        assert!(session_line(&g, Some(4200)).contains("10,000 credits a month"));
        assert!(hook_line(&g, Some(0)).contains("used up"));
    }

    #[test]
    fn the_out_of_credits_result_keeps_the_work_and_offers_the_upgrade() {
        let g = guest();
        let without = limit_result_text(LimitKind::OutOfCredits, &g, None);
        assert!(without.starts_with(GUEST_LIMIT_MARKER));
        assert!(without.contains("all 5,000 of its free credits"));
        assert!(without.contains("kept"));
        assert!(without.contains("account(action=\"upgrade\")"));
        assert!(without.contains("plan=\"pro\""));
        let link = UpgradeLink {
            url: "https://contextstream.io/claim#h=abc&intent=free".into(),
            expires_in: 900,
            intent: Intent::Free,
        };
        let with = limit_result_text(LimitKind::OutOfCredits, &g, Some(&link));
        assert!(with.contains(&link.url));
        assert!(with.contains("15 minutes"));
        assert!(!format!("{link:?}").contains("h=abc"));
    }

    #[test]
    fn refusals_are_recognised_from_errors_and_results() {
        let credits = mcp_types::Error::InsufficientCredits {
            message: "out".into(),
            required: Some(5),
            available: Some(0),
        };
        assert_eq!(
            limit_kind_from_error(&credits),
            Some(LimitKind::OutOfCredits)
        );
        let projects = mcp_types::Error::http_with_code(
            403,
            "You've reached the 1 project limit on the guest plan. Upgrade your plan to add more projects.",
            mcp_types::ErrorCode::from_status(403),
        );
        assert_eq!(
            limit_kind_from_error(&projects),
            Some(LimitKind::ProjectLimit)
        );
        let other = mcp_types::Error::http_with_code(
            403,
            "Forbidden",
            mcp_types::ErrorCode::from_status(403),
        );
        assert_eq!(limit_kind_from_error(&other), None);
        assert_eq!(
            limit_kind_from_text("[CREDITS_EXHAUSTED] This operation requires 5 credits"),
            Some(LimitKind::OutOfCredits)
        );
        assert_eq!(limit_kind_from_text("all good"), None);
    }

    #[test]
    fn a_refused_result_becomes_the_conversion_result_during_a_trial() {
        let g = guest();
        let payload = limit_payload(LimitKind::OutOfCredits, &g, None);
        assert_eq!(payload["isError"], true);
        assert_eq!(payload["content"].as_array().unwrap().len(), 1);
        let text = payload["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with(GUEST_LIMIT_MARKER));
        assert!(text.contains("account(action=\"upgrade\")"));
        let projects = limit_payload(LimitKind::ProjectLimit, &g, None);
        assert!(projects["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("includes 1 project"));
    }

    #[test]
    fn intent_defaults_to_free() {
        assert_eq!(Intent::parse(None), Intent::Free);
        assert_eq!(Intent::parse(Some("PRO")), Intent::Pro);
        assert_eq!(Intent::parse(Some("enterprise")), Intent::Free);
    }

    #[test]
    fn guest_credentials_debug_redacts_tokens() {
        let rendered = format!("{:?}", guest());
        assert!(!rendered.contains("access-secret"));
        assert!(!rendered.contains("refresh-secret"));
    }
}
