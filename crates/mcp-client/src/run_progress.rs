//! Live run progress (contract v1.3, `run_progress.v1`): what an agent is
//! doing now, written to the ContextStream API so people can watch it.
//!
//! This client keeps no run state. It uses the flat form the API offers to
//! clients like it, under the client's `/api/v1` base and with the caller's
//! own credential:
//!
//! - `POST /run-progress/report` takes the caller's stable id for a piece of
//!   work (`source_run_id`), who is working (`agent`) and whatever changed
//!   (step, checklist, links, waiting, status). The API derives the run id
//!   from the workspace, the runtime and that id, keeps the run's sequence,
//!   and writes only what changed: a report that changes nothing is a
//!   heartbeat, and a report sent twice is harmless;
//! - `GET /run-progress/runs?workspace_id&project_id&loop_id&ticket_id&active&limit`
//!   lists runs, and `GET /run-progress/runs/:run_id?workspace_id=` reads one
//!   (a run is looked up inside the workspace the caller names, never across
//!   workspaces).
//!
//! Reports are frequent and replay-safe, so `run-progress` is deliberately
//! not one of the agent write routes: no `Idempotency-Key` is sent and the
//! API's key store is not used for them.

use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use uuid::Uuid;

use crate::client::{ContextStreamClient, RequestOptions};
use mcp_types::{AuthOverride, Config, Result};

/// The credential a request carries to the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SentCredential<'a> {
    /// An API key (`X-API-Key`).
    ApiKey(&'a str),
    /// A bearer token (`Authorization: Bearer`).
    Bearer(&'a str),
}

/// The key, else the token, of one party: the caller or this process.
fn credential_of<'a>(
    api_key: &'a Option<String>,
    jwt: &'a Option<String>,
) -> Option<SentCredential<'a>> {
    let given = |value: &'a Option<String>| value.as_deref().filter(|value| !value.is_empty());
    given(api_key)
        .map(SentCredential::ApiKey)
        .or_else(|| given(jwt).map(SentCredential::Bearer))
}

/// Which of the credentials a caller presented (`auth`) its requests go to
/// the API under, exactly as the client attaches them: the caller's API key,
/// else its bearer token. `None` when the caller presented neither: what the
/// API answers then says nothing about the caller.
pub fn sent_credential(auth: &AuthOverride) -> Option<SentCredential<'_>> {
    credential_of(&auth.api_key, &auth.jwt)
}

/// The credential a request goes to the API under. A caller's own is always
/// used alone: this process's (`config`) stands in only for a caller that
/// presented none, never for one whose token or key the API may refuse.
pub(crate) fn request_credential<'a>(
    auth: Option<&'a AuthOverride>,
    config: &'a Config,
) -> Option<SentCredential<'a>> {
    auth.and_then(sent_credential)
        .or_else(|| credential_of(&config.api_key, &config.jwt))
}

impl SentCredential<'_> {
    /// Attaches the credential to an API request.
    pub(crate) fn attach(self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self {
            Self::ApiKey(key) => request.header("X-API-Key", key),
            Self::Bearer(token) => request.header("Authorization", format!("Bearer {token}")),
        }
    }
}

/// The longest subject a token may name and still count as one.
pub const MAX_SUBJECT: usize = 256;

/// The subject (`sub`) a bearer token names, when the token is a JWT that
/// names one. Read from the token as it came: nothing is verified here, so
/// this is a label for the token's own requests, never an authority (the API
/// verifies the token on every request it is sent with).
pub fn bearer_subject(token: &str) -> Option<String> {
    use base64::Engine;

    let mut segments = token.split('.');
    let (_, claims, _) = (segments.next()?, segments.next()?, segments.next()?);
    if segments.next().is_some() {
        return None;
    }
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims.trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&claims).ok()?;
    let subject = claims.get("sub")?.as_str()?.trim();
    (!subject.is_empty() && subject.len() <= MAX_SUBJECT && !subject.chars().any(char::is_control))
        .then(|| subject.to_string())
}

/// What an answer of the API says about the caller's credential its request
/// carried. Most answers say nothing: a success may come from a route that
/// never looked at the credential (the API answers what is public, and what
/// takes a credential or none, with success whatever came with the request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiAnswer {
    /// The API said whose credential it is: the user `GET /auth/me` answered
    /// with ([`ContextStreamClient::me`]). The one answer that says so, and
    /// the API gives it only for a credential it verified.
    Names(Uuid),
    /// The API refused the credential (401), on any route.
    Refuses,
}

/// Told what an answer of the API said about the caller's credential its
/// request carried.
pub type ApiAnswerObserver = fn(SentCredential<'_>, ApiAnswer);

static API_ANSWER_OBSERVER: OnceLock<ApiAnswerObserver> = OnceLock::new();

/// From now on, tell `observer` whenever an answer of the API says something
/// about a caller's own credential ([`ApiAnswer`]): the hosted gateway's
/// signs of life go out only for a credential the API said whose it is.
/// Nothing is observed until this is called, and the first observer stays.
pub fn observe_api_answers(observer: ApiAnswerObserver) {
    let _ = API_ANSWER_OBSERVER.set(observer);
}

fn tell(auth: Option<&AuthOverride>, answer: ApiAnswer) {
    let Some(observer) = API_ANSWER_OBSERVER.get() else {
        return;
    };
    if let Some(credential) = auth.and_then(sent_credential) {
        observer(credential, answer);
    }
}

/// The API answered a request sent under `auth` with the HTTP status
/// `status`. Every way the client asks the API tells this, and only a
/// refusal (401) says something about the credential: a success does not
/// say that the route looked at it.
pub(crate) fn api_answered(auth: Option<&AuthOverride>, status: u16) {
    if status == 401 {
        tell(auth, ApiAnswer::Refuses);
    }
}

/// The API answered `GET /auth/me`, sent under `auth`, with `user`: it said
/// whose credential the request carried.
pub(crate) fn api_named_caller(auth: Option<&AuthOverride>, user: Uuid) {
    if !user.is_nil() {
        tell(auth, ApiAnswer::Names(user));
    }
}

/// `agent.runtime` of every run this server reports.
pub const MCP_RUNTIME: &str = "mcp";

/// `status` values of a report.
pub const RUN_STATUSES: &[&str] = &[
    "working",
    "waiting_input",
    "waiting_approval",
    "completed",
    "partial",
    "stopped",
    "failed",
    "cancelled",
];

/// The statuses that end a run.
pub const TERMINAL_RUN_STATUSES: &[&str] =
    &["completed", "partial", "stopped", "failed", "cancelled"];

/// `state` values of a checklist item.
pub const PLAN_ITEM_STATES: &[&str] = &["next", "in_progress", "done", "skipped"];

/// `kind` values of a link.
pub const LINK_KINDS: &[&str] = &["pr", "preview", "deploy", "doc", "other"];

/// What a waiting run waits on.
pub const WAITING_ON: &[&str] = &[
    "person",
    "approval",
    "budget",
    "rate_limit",
    "sign_in",
    "dependency",
    "error",
];

/// How long one report may take. A report is a side note to the agent's
/// work: one the API has not answered by then is given up, not waited for.
pub const REPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a read of runs may take.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Which runs `GET /run-progress/runs` lists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunFilter {
    pub workspace_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub loop_id: Option<Uuid>,
    pub ticket_id: Option<Uuid>,
    /// `Some(true)`: runs still going; `Some(false)`: ended runs.
    pub active: Option<bool>,
    pub limit: Option<i64>,
}

impl RunFilter {
    fn query(&self) -> String {
        let mut params = Vec::new();
        if let Some(id) = self.workspace_id {
            params.push(format!("workspace_id={id}"));
        }
        if let Some(id) = self.project_id {
            params.push(format!("project_id={id}"));
        }
        if let Some(id) = self.loop_id {
            params.push(format!("loop_id={id}"));
        }
        if let Some(id) = self.ticket_id {
            params.push(format!("ticket_id={id}"));
        }
        if let Some(active) = self.active {
            params.push(format!("active={active}"));
        }
        if let Some(limit) = self.limit.filter(|value| *value > 0) {
            params.push(format!("limit={limit}"));
        }
        if params.is_empty() {
            String::new()
        } else {
            format!("?{}", params.join("&"))
        }
    }
}

impl ContextStreamClient {
    /// The API said who the credential of the request in hand belongs to:
    /// `user` is its answer to `GET /auth/me`.
    pub(crate) async fn caller_named(&self, user: &mcp_types::api::User) {
        let auth = crate::get_task_auth_override();
        api_named_caller(auth.as_ref(), user.id);
    }

    /// Ask the API whose credential the request in hand carries, for a side
    /// channel: `GET /auth/me`, one attempt, no retry and no session refresh.
    /// What it says is told to the observer of the API's answers
    /// ([`observe_api_answers`]).
    pub async fn name_caller_quietly(&self) -> Result<()> {
        let user: mcp_types::api::User = self
            .get_without_session_refresh(
                "/auth/me",
                RequestOptions {
                    timeout: Some(READ_TIMEOUT),
                    retries: Some(0),
                    ..RequestOptions::default()
                },
            )
            .await?;
        self.caller_named(&user).await;
        Ok(())
    }

    /// Report what a run is doing. Endpoint: `POST /run-progress/report`,
    /// answered with `{run, written, cursor}`.
    ///
    /// One attempt of [`REPORT_TIMEOUT`] plus `retries` more after a failure
    /// that is safe to resend (every one is: the API writes only what
    /// changed). A 403 is passed on as it is, with no session refresh: a
    /// report never re-initializes the session.
    pub async fn report_run_progress(&self, body: &Value, retries: u32) -> Result<Value> {
        self.post_without_session_refresh(
            "/run-progress/report",
            body,
            RequestOptions {
                timeout: Some(REPORT_TIMEOUT),
                retries: Some(retries),
                ..RequestOptions::default()
            },
        )
        .await
    }

    /// Runs the caller can read. Endpoint:
    /// `GET /run-progress/runs?workspace_id&project_id&loop_id&ticket_id&active&limit`,
    /// answered with `{runs}`. The filter is sent as given: no default scope
    /// is added here.
    pub async fn list_run_progress(&self, filter: &RunFilter) -> Result<Value> {
        self.get_with_options(
            &format!("/run-progress/runs{}", filter.query()),
            RequestOptions {
                timeout: Some(READ_TIMEOUT),
                ..RequestOptions::default()
            },
        )
        .await
    }

    /// One run of a workspace. Endpoint:
    /// `GET /run-progress/runs/:run_id?workspace_id=`; the workspace is
    /// required, and a run of another workspace is not found.
    pub async fn get_run_progress(&self, workspace_id: Uuid, run_id: Uuid) -> Result<Value> {
        self.get_with_options(
            &format!("/run-progress/runs/{run_id}?workspace_id={workspace_id}"),
            RequestOptions {
                timeout: Some(READ_TIMEOUT),
                ..RequestOptions::default()
            },
        )
        .await
    }

    /// [`Self::get_run_progress`] for a side channel (a sign of life): one
    /// attempt, no retry and no session refresh, so a 403 or a 404 comes
    /// back as it is and nothing is logged above debug.
    pub async fn get_run_progress_quietly(
        &self,
        workspace_id: Uuid,
        run_id: Uuid,
    ) -> Result<Value> {
        self.get_without_session_refresh(
            &format!("/run-progress/runs/{run_id}?workspace_id={workspace_id}"),
            RequestOptions {
                timeout: Some(READ_TIMEOUT),
                retries: Some(0),
                ..RequestOptions::default()
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_callers_own_credential_is_never_replaced_by_the_processes() {
        let auth = |api_key: Option<&str>, jwt: Option<&str>| AuthOverride {
            api_key: api_key.map(str::to_string),
            jwt: jwt.map(str::to_string),
            ..Default::default()
        };
        let process = |api_key: Option<&str>, jwt: Option<&str>| Config {
            api_key: api_key.map(str::to_string),
            jwt: jwt.map(str::to_string),
            ..Config::default()
        };
        for config in [
            process(Some("process-key"), Some("process-token")),
            process(Some("process-key"), None),
            process(None, Some("process-token")),
            process(None, None),
        ] {
            // The caller's key goes first, then its token, whatever this
            // process holds.
            for (caller, sent) in [
                (
                    auth(Some("key"), Some("token")),
                    SentCredential::ApiKey("key"),
                ),
                (auth(Some("key"), None), SentCredential::ApiKey("key")),
                (auth(None, Some("token")), SentCredential::Bearer("token")),
                (
                    auth(Some(""), Some("token")),
                    SentCredential::Bearer("token"),
                ),
            ] {
                assert_eq!(sent_credential(&caller), Some(sent));
                assert_eq!(request_credential(Some(&caller), &config), Some(sent));
            }
            // A caller that presented nothing goes out under the process's.
            let own = credential_of(&config.api_key, &config.jwt);
            for caller in [auth(None, None), auth(Some(""), Some(""))] {
                assert_eq!(sent_credential(&caller), None);
                assert_eq!(request_credential(Some(&caller), &config), own);
            }
            assert_eq!(request_credential(None, &config), own);
        }
    }

    #[test]
    fn a_filter_sends_only_what_was_given() {
        assert_eq!(RunFilter::default().query(), "");
        let workspace = Uuid::new_v4();
        let ticket = Uuid::new_v4();
        let filter = RunFilter {
            workspace_id: Some(workspace),
            ticket_id: Some(ticket),
            active: Some(true),
            limit: Some(0),
            ..RunFilter::default()
        };
        assert_eq!(
            filter.query(),
            format!("?workspace_id={workspace}&ticket_id={ticket}&active=true")
        );
        let ended = RunFilter {
            active: Some(false),
            limit: Some(5),
            ..RunFilter::default()
        };
        assert_eq!(ended.query(), "?active=false&limit=5");
    }

    #[test]
    fn every_terminal_status_is_a_status() {
        for status in TERMINAL_RUN_STATUSES {
            assert!(RUN_STATUSES.contains(status), "{status}");
        }
        assert!(!TERMINAL_RUN_STATUSES.contains(&"working"));
        assert!(!TERMINAL_RUN_STATUSES.contains(&"waiting_input"));
    }
}
