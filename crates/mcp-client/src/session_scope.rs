//! The scope of a session at the HTTP gateway, where the process that answers
//! may not be the one that answered `init`.
//!
//! The workspace a client's `init` chose is kept by the gateway process that
//! answered it. After a restart, or on another process, the same client sends
//! the same session id and nothing is known of it. The gateway therefore gives
//! the API the scope each session has ([`ContextStreamClient::keep_session_scope`])
//! and reads it back when a session is new to it
//! ([`ContextStreamClient::kept_session_scope`]).
//!
//! Where that fails, a save that names no workspace would go to the account's
//! default one, and nobody would be told. So it is not sent, and the caller is
//! asked to run `init`: the transport says which session a request names
//! ([`run_in_session`]), and the client asks [`refusal`] before it sends any
//! request, whichever tool made it.

use crate::client::RequestOptions;
use crate::ContextStreamClient;
use mcp_types::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The session a request names, by the transport's id: the `mcp-session-id`
/// header, never an id a tool's arguments give.
#[derive(Debug)]
pub struct NamedSession {
    id: String,
    unknown: AtomicBool,
    refused_saves: AtomicU32,
}

impl NamedSession {
    /// `unknown`: this process does not know where the session saves.
    pub fn new(id: String, unknown: bool) -> Arc<Self> {
        Arc::new(Self {
            id,
            unknown: AtomicBool::new(unknown),
            refused_saves: AtomicU32::new(0),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_unknown(&self) -> bool {
        self.unknown.load(Ordering::Acquire)
    }

    /// How many saves [`refusal`] stopped in this request since the last time
    /// this was asked.
    pub fn take_refused_saves(&self) -> u32 {
        self.refused_saves.swap(0, Ordering::AcqRel)
    }

    /// The session's scope was restored.
    pub fn now_known(&self) {
        self.unknown.store(false, Ordering::Release);
    }
}

tokio::task_local! {
    static TASK_SESSION: Arc<NamedSession>;
}

/// Run a future for a request that names `session`.
pub async fn run_in_session<F, Fut>(session: Arc<NamedSession>, f: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    TASK_SESSION.scope(session, f()).await
}

/// The session the request in hand names. `None` for a request that names
/// none, and outside an HTTP request.
pub fn current() -> Option<Arc<NamedSession>> {
    TASK_SESSION.try_with(Clone::clone).ok()
}

/// Whether the request in hand names a session this process does not know.
/// Never outside an HTTP request.
pub fn unknown() -> bool {
    TASK_SESSION
        .try_with(|session| session.is_unknown())
        .unwrap_or(false)
}

/// How long the API is given to answer for a session's scope.
pub const SCOPE_TIMEOUT: Duration = Duration::from_millis(1_800);
const SCOPE_ROUTE: &str = "/session/scope";

/// A session's scope as the API keeps it for the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptScope {
    pub workspace_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
}

/// The API's answer: `current` says that the gateway itself gave this scope
/// ([`ContextStreamClient::keep_session_scope`]). What `init` last resolved is
/// not enough: other calls move a session as well.
#[derive(Deserialize)]
struct ScopeAnswer {
    #[serde(flatten)]
    scope: KeptScope,
    #[serde(default)]
    current: bool,
}

fn options() -> Option<RequestOptions> {
    Some(RequestOptions {
        timeout: Some(SCOPE_TIMEOUT),
        retries: Some(0),
        ..RequestOptions::default()
    })
}

impl ContextStreamClient {
    /// The scope the session `session_id` of this caller had when a gateway
    /// last answered it. The API looks under the user of the request's own
    /// credential. `None`: it has none, or none that is sure to be current.
    pub async fn kept_session_scope(&self, session_id: &str) -> Result<Option<KeptScope>> {
        let id = urlencoding::encode(session_id);
        let path = format!("{SCOPE_ROUTE}?session_id={id}");
        match self
            .request_with_replay::<ScopeAnswer, ()>("GET", &path, None, options(), false)
            .await
        {
            Ok(answer) => {
                Ok(Some(answer.scope)
                    .filter(|scope| answer.current && scope.workspace_id.is_some()))
            }
            Err(mcp_types::Error::Http { status: 404, .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Give the API the scope the session `session_id` of this caller has now,
    /// for the next process that answers it. Without a workspace, the one kept
    /// before is dropped.
    pub async fn keep_session_scope(&self, session_id: &str, scope: KeptScope) -> Result<()> {
        let body = serde_json::json!({
            "session_id": session_id,
            "workspace_id": scope.workspace_id,
            "project_id": scope.project_id,
        });
        self.request_with_replay::<Value, _>("PUT", SCOPE_ROUTE, Some(body), options(), false)
            .await
            .map(drop)
    }
}

/// The collections a record is created in, whose workspace the API takes from
/// the request and else chooses itself. Not here, because they mean to work
/// without one: a new workspace, a skill (it belongs to its owner), presence
/// and hook reports, run progress, `flash`, account settings, and feedback on an
/// answer, which is found by its id. A write under
/// a record's own path (`/todos/{id}`, `/workspaces/{id}/...`) has that
/// record's workspace.
const CREATES: &[&str] = &[
    "backlog-views",
    "capsules",
    "context/coaching/rules",
    "coordination/messages",
    "coordinations",
    "diagrams",
    "discussions",
    "docs",
    "docs/roadmap",
    "experiments",
    "feeds",
    "feeds/ensure",
    "goals",
    "graph/entities",
    "graph/entities/domain-packs",
    "graph/entities/events",
    "graph/entities/relations",
    "handoffs",
    "incidents",
    "integration-runtime/action",
    "integrations/notion/databases",
    "integrations/notion/pages",
    "key-results",
    "lessons",
    "memory/decisions",
    "memory/events",
    "memory/events/ingest",
    "memory/nodes",
    "plans",
    "projects",
    "qa_agent/kb",
    "questions",
    "releases",
    "reminders",
    "reviews",
    "risks",
    "session/remember",
    "sprints",
    "tasks",
    "tickets",
    "todos",
];

/// The fields that say which workspace a new record belongs to. The API takes
/// a task's from its plan.
const NAMES_SCOPE: &[&str] = &["workspace_id", "project_id", "plan_id"];

fn is_create(method: &str, path: &str) -> bool {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let route = path
        .strip_prefix("/api/v1/")
        .unwrap_or(path)
        .trim_matches('/');
    method.eq_ignore_ascii_case("POST") && CREATES.contains(&route)
}

fn names_scope(value: &Value) -> bool {
    NAMES_SCOPE.iter().any(|field| {
        value
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty())
    })
}

/// Whether the caller's connection settles the workspace: it pins one in a
/// header, which goes out with every request, or its key is limited to one.
fn connection_names_workspace() -> bool {
    crate::get_task_auth_override().is_some_and(|auth| {
        auth.workspace_id.is_some()
            || auth.api_key.is_some_and(|key| {
                key.trim()
                    .starts_with(crate::deliveries::WORKSPACE_KEY_PREFIX)
            })
    })
}

/// Why this request is not sent, when it creates a record in a session this
/// process does not know and nothing in it says in which workspace.
pub(crate) fn refusal<B: Serialize>(
    method: &str,
    path: &str,
    body: &Option<B>,
) -> Option<mcp_types::Error> {
    if !unknown() || !is_create(method, path) || connection_names_workspace() {
        return None;
    }
    let body = body
        .as_ref()
        .and_then(|body| serde_json::to_value(body).ok());
    if body.as_ref().is_some_and(names_scope) {
        return None;
    }
    if let Some(session) = current() {
        session.refused_saves.fetch_add(1, Ordering::AcqRel);
    }
    Some(mcp_types::Error::Config(
        "workspace_id is required to save this but was not set. Run init first, or pass \
         workspace_id. Nothing was saved: this server does not know this session, and may have \
         restarted since its init."
            .to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn run_in_session<F, Fut>(unknown: bool, f: F) -> Fut::Output
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future,
    {
        super::run_in_session(NamedSession::new("id".into(), unknown), f).await
    }

    #[tokio::test]
    async fn only_a_create_that_names_no_scope_in_an_unknown_session_is_refused() {
        let id = "11111111-1111-4111-8111-111111111111";
        let refused = |method: &str, path: &str, body: Value| {
            let (method, path) = (method.to_string(), path.to_string());
            run_in_session(true, move || async move {
                refusal(&method, &path, &Some(body)).is_some()
            })
        };
        for route in CREATES {
            for path in [format!("/{route}"), format!("/api/v1/{route}")] {
                assert!(
                    refused("POST", &path, json!({"title": "x"})).await,
                    "{path}"
                );
            }
            for field in NAMES_SCOPE {
                assert!(!refused("POST", &format!("/{route}"), json!({*field: id})).await);
            }
            let unset = json!({"workspace_id": null, "project_id": ""});
            assert!(refused("POST", &format!("/{route}"), unset).await);
        }
        for (method, path) in [
            ("GET", "/todos"),
            ("PATCH", "/todos/11111111-1111-4111-8111-111111111111"),
            (
                "POST",
                "/todos/11111111-1111-4111-8111-111111111111/complete",
            ),
            ("POST", "/workspaces"),
            ("POST", "/skills"),
            ("POST", "/session/init"),
            ("POST", "/session/recall"),
            ("POST", "/memory/search"),
            ("POST", "/search/hybrid"),
            ("POST", "/context/smart"),
            ("POST", "/context/hook"),
            ("POST", "/coordination/check-in"),
            ("POST", "/run-progress/report"),
            ("POST", "/qa_agent/feedback"),
        ] {
            assert!(
                !refused(method, path, json!({"title": "x"})).await,
                "{path}"
            );
        }

        let body = Some(json!({"title": "x"}));
        for auth in [
            mcp_types::AuthOverride {
                api_key: Some("cbiq_0123".into()),
                workspace_id: Some(id.parse().unwrap()),
                ..Default::default()
            },
            mcp_types::AuthOverride {
                api_key: Some("cbiq_ws_0123".into()),
                ..Default::default()
            },
        ] {
            let call = run_in_session(true, || async { refusal("POST", "/todos", &body) });
            assert!(crate::run_with_auth_override(auth, || call).await.is_none());
        }

        // A known session, and no HTTP request at all.
        assert!(
            run_in_session(false, || async { refusal("POST", "/todos", &body) })
                .await
                .is_none()
        );
        assert!(refusal("POST", "/todos", &body).is_none());
        // Work a request leaves behind is still that request's.
        let spawned = run_in_session(true, || async {
            crate::spawn_with_task_context(async { unknown() }).await
        });
        assert!(spawned.await.unwrap());
        // Once its scope is restored, the session is known to all its work.
        let session = NamedSession::new("id".into(), true);
        super::run_in_session(session.clone(), || async {
            assert!(refusal("POST", "/todos", &body).is_some());
            session.now_known();
            assert!(refusal("POST", "/todos", &body).is_none());
        })
        .await;
    }
}
