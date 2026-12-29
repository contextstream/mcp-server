//! Cross-workspace agent coordination.

use async_trait::async_trait;
use mcp_client::ContextStreamClient;
use mcp_types::{
    tool::{ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

use crate::domains::coordination_queue::{format_queue, shown_messages};
use crate::domains::display_title;
use crate::domains::lookup::{self, Lookup, LookupAction, LookupCandidate, LookupContext};
use crate::domains::row_text::{cut_line, day, Shares};
use crate::registry::ToolHandler;
use crate::schema::SchemaBuilder;

/// What a coordination id names, in messages.
const COORDINATION_RECORD: lookup::RecordKind<'static> = lookup::RecordKind::new(
    "coordination item or notice",
    "coordination items or notices",
);

const VALID_ACTIONS: &[&str] = &[
    "check_in",
    "agents",
    "set_title",
    "register",
    "queue",
    "inbox",
    "messages",
    "list",
    "get",
    "share",
    "send",
    "route_preview",
    "read",
    "ack",
    "reply",
    "dismiss",
    "settings",
];

/// Coordination targeting modes accepted by `POST /coordination/messages`.
pub const VALID_MODES: &[&str] = &["direct", "role", "smart", "broadcast"];

/// Delivery strategies accepted by `POST /coordination/messages`.
pub const VALID_DELIVERY_STRATEGIES: &[&str] = &["interrupt_now", "next_turn", "inbox_only"];

/// Priorities/urgencies accepted by Coordination v3.
pub const VALID_PRIORITIES: &[&str] = &["blocking", "important", "normal", "info"];

/// Agent presence statuses.
pub const VALID_AGENT_STATUSES: &[&str] = &["online", "working", "idle", "offline"];

/// Team visibility levels for member preferences.
pub const VALID_VISIBILITY_LEVELS: &[&str] = &[
    "off",
    "presence_only",
    "titles_and_activity",
    "full_coordination",
];

/// Team message receive filters for member preferences.
pub const VALID_RECEIVE_FROM: &[&str] = &["all_team", "project_members", "direct_only"];

/// Team coordination scopes for workspace policy.
pub const VALID_TEAM_SCOPES: &[&str] = &["workspace", "shared_projects_only", "explicit_members"];

/// Who may send team-wide broadcasts.
pub const VALID_BROADCAST_PERMISSIONS: &[&str] = &["admins", "members"];

/// Coordination item kinds accepted by `POST /coordinations`. Validated
/// client-side so a typo fails fast instead of round-tripping a 4xx. This
/// list must stay identical to the API's `coordination_kind_is_known`
/// (decision, constraint, api_contract, risk, status, knowledge): 1.0.1
/// shipped a divergent list and every `status`/`risk` share failed client-side
/// while the only client-accepted default (`note`) was refused by the API.
pub const VALID_KINDS: &[&str] = &[
    "decision",
    "constraint",
    "api_contract",
    "risk",
    "status",
    "knowledge",
];

/// Kind applied when `share` omits one; matches the API default.
pub const DEFAULT_KIND: &str = "knowledge";

/// Default number of `[COORDINATION]` lines rendered by `context()` /
/// `session(action="ground")` before the `… N more` trailer.
pub const NOTICE_RENDER_LIMIT: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoordinationInput {
    pub action: String,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    pub host_session_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_key: Option<String>,
    pub task_summary: Option<String>,
    pub current_activity: Option<String>,
    pub id: Option<String>,
    pub notice_id: Option<String>,
    pub title: Option<String>,
    pub subject: Option<String>,
    pub summary: Option<String>,
    pub body: Option<String>,
    pub why_it_matters: Option<String>,
    pub kind: Option<String>,
    pub priority: Option<String>,
    pub urgency: Option<String>,
    pub delivery_strategy: Option<String>,
    pub role: Option<String>,
    pub aliases: Option<Vec<String>>,
    pub status: Option<String>,
    pub team_visible: Option<bool>,
    pub target_workspace_ids: Option<Vec<String>>,
    pub target_project_ids: Option<Vec<String>>,
    pub mode: Option<String>,
    pub target_agent_ids: Option<Vec<String>>,
    pub target_roles: Option<Vec<String>>,
    pub target_device_id: Option<String>,
    pub device_id: Option<String>,
    pub include_team: Option<bool>,
    pub include_recent: Option<bool>,
    pub include_delivered: Option<bool>,
    pub mine_only: Option<bool>,
    pub parent_id: Option<String>,
    pub thread_id: Option<String>,
    pub client_msg_id: Option<String>,
    pub expires_at: Option<String>,
    pub after: Option<String>,
    pub filter: Option<String>,
    pub state: Option<String>,
    pub enabled: Option<bool>,
    pub team_coordination_enabled: Option<bool>,
    pub team_scope: Option<String>,
    pub allow_cross_member_discovery: Option<bool>,
    pub allow_cross_member_messaging: Option<bool>,
    pub allow_cross_member_role_routing: Option<bool>,
    pub allow_cross_member_broadcast: Option<bool>,
    pub broadcast_permission: Option<String>,
    pub bison_routing_enabled: Option<bool>,
    pub bison_cross_member_routing: Option<bool>,
    pub default_member_opt_in: Option<bool>,
    pub member_opt_in: Option<bool>,
    pub visibility_level: Option<String>,
    pub receive_from: Option<String>,
    pub default_agent_team_visible: Option<bool>,
    pub expose_device_name: Option<bool>,
    pub expose_activity_summary: Option<bool>,
    pub limit: Option<i64>,
    /// Reply text for action=reply.
    pub message: Option<String>,
    /// Presence metadata for check_in, e.g. {"git": {"branch", "commit"}}.
    pub metadata: Option<Value>,
    /// For action=share/send: agent title/handle, role, or session id to address.
    pub to: Option<String>,
}

// A notice action names its workspace so the API looks the notice up on that
// workspace's home primary (#309).
const SCOPE_DEFAULTED_ACTIONS: &[&str] = &[
    "check_in",
    "agents",
    "set_title",
    "register",
    "queue",
    "inbox",
    "messages",
    "list",
    "share",
    "send",
    "route_preview",
    "settings",
    "get",
    "read",
    "ack",
    "reply",
    "dismiss",
];

/// Fill the scope a call left out from the session's. Returns true when the
/// session's project was not borrowed because the call names another
/// workspace than the session's.
fn fill_scope_defaults(
    input: &mut CoordinationInput,
    (workspace, project): (Option<Uuid>, Option<Uuid>),
) -> bool {
    let explicit_ws = input
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_proj = input
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let names_another_workspace = explicit_ws.is_some_and(|raw| match Uuid::parse_str(raw) {
        Ok(named) => Some(named) != workspace,
        Err(_) => true,
    });
    let (gave_workspace, gave_project) = (explicit_ws.is_some(), explicit_proj.is_some());
    if !gave_workspace {
        input.workspace_id = workspace.map(|id| id.to_string());
    }
    if !gave_project && !names_another_workspace {
        input.project_id = project.map(|id| id.to_string());
    }
    !gave_project && names_another_workspace && project.is_some()
}

pub struct CoordinationTool {
    client: ContextStreamClient,
    session: Option<Arc<mcp_session::SessionManager>>,
}

impl CoordinationTool {
    pub fn new(client: ContextStreamClient) -> Self {
        Self {
            client,
            session: None,
        }
    }

    pub fn with_session(mut self, session: Arc<mcp_session::SessionManager>) -> Self {
        self.session = Some(session);
        self
    }

    fn parse_uuid(value: &Option<String>, field: &str) -> Result<Option<Uuid>> {
        match value.as_deref().map(str::trim) {
            Some("") | None => Ok(None),
            Some(s) => {
                Ok(Some(Uuid::parse_str(s).map_err(|_| {
                    Error::Validation(format!("Invalid {field}"))
                })?))
            }
        }
    }

    /// A coordination item or notice id: a whole UUID, or the start of one (8+
    /// characters, as reports quote them) that names exactly one item or
    /// notice in the caller's own inbox. Never another account's. A start that
    /// several entries share is answered with them; one that none has is
    /// refused, saying what to do instead.
    async fn coordination_id(
        &self,
        action: &str,
        raw: &str,
        param: &str,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
    ) -> Result<Lookup> {
        let raw = raw.trim();
        if let Ok(id) = Uuid::parse_str(raw) {
            return Ok(Lookup::Found(lookup::Found::by_id(id)));
        }
        if lookup::id_prefix(raw).is_none() {
            return Err(Error::refused(
                mcp_types::ValidationReason::InvalidValue,
                format!(
                    "{param} \"{raw}\" is not an id: pass the whole 36-character id, or its first 8 or more characters, as coordination(action=\"inbox\") lists them."
                ),
            ));
        }
        let session_id = match self.session.as_deref() {
            Some(session) => session.state().await.api_session_id.clone(),
            None => None,
        };
        let inbox = self
            .client
            .coordination_inbox(workspace_id, project_id, session_id.as_deref(), Some(200))
            .await?;
        let candidates: Vec<LookupCandidate> = ["items", "notices"]
            .iter()
            .filter_map(|key| inbox_payload(&inbox).get(*key).and_then(Value::as_array))
            .flatten()
            .filter_map(|entry| LookupCandidate::from_item(entry, &["title", "reason", "summary"]))
            .collect();
        let retry = format!("coordination(action=\"{action}\", {param}=\"<id>\")");
        lookup::resolve_id_reference(
            &LookupContext {
                kind: COORDINATION_RECORD,
                action: LookupAction::READ,
                retry: &retry,
                hint: None,
                argument: param,
                listing: "coordination(action=\"inbox\")",
            },
            raw,
            &candidates,
        )
    }

    /// ack and dismiss take a notice's id, but agents also pass the id of the
    /// coordination item the notice is about: the `item=<id>` that opens each
    /// [COORDINATION] line, or an id from the inbox's items. Five of the 26
    /// failed tool calls of 2026-11-25/26 were that, each answered "not one of
    /// this session's notices". After the API's 404, an id that names an item
    /// the caller can see stands for the caller's open notices about it.
    #[allow(clippy::too_many_arguments)]
    async fn notices_about_item(
        &self,
        verb: NoticeVerb,
        raw: &str,
        id: Uuid,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        session_id: Option<&str>,
        error: Error,
    ) -> Result<ToolResult> {
        if !matches!(error, Error::Http { status: 404, .. }) {
            return Err(error);
        }
        let Ok(item) = self.client.get_coordination_item(id).await else {
            return Err(not_this_sessions_notice(raw, error));
        };
        let state_session = match self.session.as_deref() {
            Some(session) => session.state().await.api_session_id.clone(),
            None => None,
        };
        let session_id = state_session.or_else(|| {
            session_id
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        });
        let Ok(inbox) = self
            .client
            .coordination_inbox(workspace_id, project_id, session_id.as_deref(), Some(100))
            .await
        else {
            return Err(not_this_sessions_notice(raw, error));
        };
        let uuid_of = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .and_then(|text| Uuid::parse_str(text).ok())
        };
        let notices: Vec<Uuid> = inbox_notices(&inbox)
            .iter()
            .filter(|notice| uuid_of(notice, "item_id") == Some(id))
            .filter_map(|notice| uuid_of(notice, "id"))
            .collect();
        let payload = item.get("data").unwrap_or(&item);
        let title = payload
            .get("title")
            .and_then(Value::as_str)
            .map(|title| one_line(title, 120))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "untitled".to_string());
        let name = verb.name();
        if notices.is_empty() {
            return Ok(ToolResult::with_structured(
                format!(
                    "`{raw}` is the coordination item \"{title}\", not a notice, and no open notice in your inbox is about it, so there was nothing to {name}. {name} takes the notice_id at the end of a [COORDINATION] line; coordination(action=\"inbox\") lists your open notices."
                ),
                serde_json::json!({"item_id": id, "notices": []}),
            ));
        }
        let listed = notices
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        if notices.len() > 1 && session_id.is_none() {
            // Each notice is a session's; without the caller's session, acking
            // them all would take the item from the user's other live agents.
            return Err(Error::refused(
                mcp_types::ValidationReason::InvalidValue,
                format!(
                    "`notice_id` {raw} is the coordination item \"{title}\", not a notice, and {} of your sessions have a notice about it: {listed}. Pass the notice_id your session was given (at the end of its [COORDINATION] line), or your session_id.",
                    notices.len()
                ),
            ));
        }
        let mut done = Vec::with_capacity(notices.len());
        for notice in &notices {
            done.push(match verb {
                NoticeVerb::Ack => {
                    self.client
                        .ack_coordination_notice(*notice, workspace_id)
                        .await?
                }
                NoticeVerb::Dismiss => {
                    self.client
                        .dismiss_coordination_notice(*notice, workspace_id)
                        .await?
                }
            });
        }
        Ok(ToolResult::with_structured(
            format!(
                "{} coordination notice {listed}: `{raw}` is the coordination item \"{title}\" it is about, not the notice itself.",
                verb.past()
            ),
            serde_json::json!({"item_id": id, "notices": done}),
        ))
    }

    fn parse_uuid_list(values: &Option<Vec<String>>) -> Result<Vec<Uuid>> {
        let Some(values) = values else {
            return Ok(Vec::new());
        };
        values
            .iter()
            .map(|s| {
                Uuid::parse_str(s).map_err(|_| Error::Validation(format!("Invalid uuid: {s}")))
            })
            .collect()
    }

    async fn resolve_session_id(&self, explicit: Option<&str>) -> Option<String> {
        if let Some(id) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(id.to_string());
        }
        super::scope::current_session_id(self.session.as_deref()).await
    }

    /// The ids a check-in as `session_id` gives of the client's session and of
    /// that one's parent. An agent writes them from memory (`said`), and its
    /// client knows them, so the client's word goes first where the agent
    /// checks itself in. A check-in under another id, or one that names a
    /// parent the client knows nothing of, may be somebody else's: the agent
    /// speaks for a worker of its own, and the ids are as it wrote them. A
    /// subagent speaks for nobody else. It may have been told the id of the
    /// session it works for, and must not check in as that one.
    async fn host_session_of(
        &self,
        session_id: &str,
        said: Option<String>,
        said_parent: Option<String>,
    ) -> (Option<String>, Option<String>) {
        let Some(host) = mcp_client::host_session::current() else {
            return (said, said_parent);
        };
        let own = self.resolve_session_id(None).await;
        let is_itself = own.as_deref() == Some(session_id) || host.id == session_id;
        if host.parent.is_none() && (!is_itself || said_parent.is_some()) {
            return (said, said_parent);
        }
        (Some(host.id), host.parent)
    }

    async fn resolve_caller_context(
        &self,
        explicit_title: Option<&str>,
        explicit_role: Option<&str>,
    ) -> (
        mcp_client::agent_handle::CallerAgentIdentity,
        Option<String>,
        Option<String>,
        Option<String>,
    ) {
        let is_http = self.client.config().await.is_http_transport;
        let (folder, saved_agent_id, saved_title, saved_role) = match self.session.as_deref() {
            Some(session) => {
                let state = session.state().await;
                (
                    state.folder_path,
                    state.coordination_agent_id,
                    state.agent_title,
                    state.agent_role,
                )
            }
            None => (None, None, None, None),
        };
        let mut identity = mcp_client::agent_handle::resolve_caller_identity(
            is_http,
            folder.as_deref(),
            if is_http {
                None
            } else {
                ContextStreamClient::local_machine_id()
            },
        );
        if let Some(title) = explicit_title
            .and_then(mcp_client::agent_handle::normalize_agent_title)
            .or(saved_title)
        {
            identity.title = Some(title);
        }
        let resolved_role = explicit_role
            .and_then(mcp_client::agent_handle::normalize_canonical_role)
            .map(str::to_string)
            .or(saved_role)
            .or_else(|| {
                identity
                    .title
                    .as_deref()
                    .and_then(mcp_client::agent_handle::infer_role_from_title)
                    .map(str::to_string)
            })
            .or_else(|| identity.role.map(str::to_string));
        let repo_name = folder.as_deref().and_then(|p| {
            std::path::Path::new(p.trim_end_matches('/'))
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
        });
        (identity, saved_agent_id, resolved_role, repo_name)
    }
}

fn validate_optional_enum(
    value: Option<&str>,
    allowed: &[&str],
    field: &str,
) -> Result<Option<String>> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = raw.to_ascii_lowercase();
    if allowed.contains(&lower.as_str()) {
        Ok(Some(lower))
    } else {
        Err(Error::Validation(format!(
            "Invalid {field} '{raw}'. Use one of: {}",
            allowed.join(", ")
        )))
    }
}

fn clean_nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn has_v3_send_fields(input: &CoordinationInput) -> bool {
    input.mode.is_some()
        || input
            .target_agent_ids
            .as_ref()
            .is_some_and(|v| !v.is_empty())
        || input.target_roles.as_ref().is_some_and(|v| !v.is_empty())
        || input.target_device_id.is_some()
        || input.include_team.is_some()
        || input.subject.is_some()
        || input.body.is_some()
        || input.priority.is_some()
        || input.urgency.is_some()
        || input.delivery_strategy.is_some()
        || input.parent_id.is_some()
        || input.thread_id.is_some()
        || input.client_msg_id.is_some()
        || input.expires_at.is_some()
}

fn has_v3_workspace_settings(input: &CoordinationInput) -> bool {
    input.team_coordination_enabled.is_some()
        || input.team_scope.is_some()
        || input.allow_cross_member_discovery.is_some()
        || input.allow_cross_member_messaging.is_some()
        || input.allow_cross_member_role_routing.is_some()
        || input.allow_cross_member_broadcast.is_some()
        || input.broadcast_permission.is_some()
        || input.bison_routing_enabled.is_some()
        || input.bison_cross_member_routing.is_some()
        || input.default_member_opt_in.is_some()
}

fn has_member_preferences(input: &CoordinationInput) -> bool {
    input.member_opt_in.is_some()
        || input.visibility_level.is_some()
        || input.receive_from.is_some()
        || input.default_agent_team_visible.is_some()
        || input.expose_device_name.is_some()
        || input.expose_activity_summary.is_some()
}

#[async_trait]
impl ToolHandler for CoordinationTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let mut input: CoordinationInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        let action = input.action.to_lowercase();
        let explicit_project_id = input.project_id.is_some();
        let mut project_not_borrowed = false;
        if SCOPE_DEFAULTED_ACTIONS.contains(&action.as_str()) {
            let defaults =
                super::scope::read_scope_defaults(&self.client, self.session.as_deref()).await;
            project_not_borrowed = fill_scope_defaults(&mut input, defaults);
        }
        let workspace_id = Self::parse_uuid(&input.workspace_id, "workspace_id")?;
        let project_id = Self::parse_uuid(&input.project_id, "project_id")?;

        match action.as_str() {
            "check_in" | "register" | "set_title" => {
                let clear_title = matches!(input.title.as_deref().map(str::trim), Some(""));
                let explicit_title = input
                    .title
                    .as_deref()
                    .and_then(mcp_client::agent_handle::normalize_agent_title);
                if action == "set_title"
                    && !clear_title
                    && explicit_title.is_none()
                    && input.role.is_none()
                    && input.team_visible.is_none()
                    && input.aliases.is_none()
                    && input.status.is_none()
                {
                    return Err(Error::Validation(
                        "set_title requires at least one of title, role, aliases, team_visible, or status"
                            .into(),
                    ));
                }
                let explicit_role = match input
                    .role
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => Some(
                        mcp_client::agent_handle::normalize_canonical_role(raw)
                            .ok_or_else(|| {
                                Error::Validation(format!(
                                    "Unknown canonical role '{raw}'. Use one of: {}",
                                    mcp_client::agent_handle::CANONICAL_ROLES.join(", ")
                                ))
                            })?
                            .to_string(),
                    ),
                    None => None,
                };
                let status = validate_optional_enum(
                    input.status.as_deref(),
                    VALID_AGENT_STATUSES,
                    "status",
                )?;
                let (mut identity, saved_agent_id, resolved_role, repo_name) = self
                    .resolve_caller_context(explicit_title.as_deref(), explicit_role.as_deref())
                    .await;
                if clear_title {
                    identity.title = None;
                }
                let target_agent_id = clean_nonempty(input.agent_id.as_deref()).or(saved_agent_id);

                // If set_title targets an already-registered agent_id and the caller
                // didn't explicitly ask for a fresh session check-in, PATCH the agent directly.
                if action == "set_title" && target_agent_id.is_some() && input.session_id.is_none()
                {
                    let aid = target_agent_id.clone().unwrap();
                    let mut patch_body = serde_json::json!({});
                    if let Some(ws) = workspace_id {
                        patch_body["workspace_id"] = serde_json::json!(ws);
                    }
                    if clear_title {
                        patch_body["title"] = serde_json::json!("");
                        patch_body["clear_title"] = serde_json::json!(true);
                    } else if let Some(ref title) = explicit_title {
                        patch_body["title"] = serde_json::json!(title);
                    }
                    if let Some(ref role) = explicit_role.or_else(|| {
                        explicit_title
                            .as_deref()
                            .and_then(mcp_client::agent_handle::infer_role_from_title)
                            .map(str::to_string)
                    }) {
                        patch_body["role"] = serde_json::json!(role);
                    }
                    if let Some(ref aliases) = input.aliases {
                        patch_body["aliases"] = serde_json::json!(aliases);
                    }
                    if let Some(tv) = input.team_visible {
                        patch_body["team_visible"] = serde_json::json!(tv);
                    }
                    if let Some(ref st) = status {
                        patch_body["status"] = serde_json::json!(st);
                    }
                    if let Some(ref activity) = clean_nonempty(input.current_activity.as_deref())
                        .or_else(|| clean_nonempty(input.task_summary.as_deref()))
                    {
                        patch_body["current_activity"] = serde_json::json!(activity);
                    }
                    let result = self
                        .client
                        .update_coordination_agent(&aid, patch_body)
                        .await?;
                    if let Some(session) = self.session.as_deref() {
                        let agent = result
                            .get("data")
                            .unwrap_or(&result)
                            .get("agent")
                            .unwrap_or_else(|| result.get("data").unwrap_or(&result));
                        let returned_title = agent
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        if clear_title && returned_title.is_none() {
                            session.clear_coordination_title().await;
                        }
                        session
                            .set_coordination_identity(
                                agent
                                    .get("agent_id")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .or(Some(aid)),
                                returned_title.or(if clear_title { None } else { explicit_title }),
                                agent
                                    .get("role")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .or(resolved_role),
                            )
                            .await;
                    }
                    return Ok(ToolResult::with_structured(
                        format_agent_update(&result),
                        result,
                    ));
                }

                let session_id = self
                    .resolve_session_id(input.session_id.as_deref())
                    .await
                    .ok_or_else(|| {
                        Error::Validation(
                            "session_id is required for check_in (pass session_id or call init first)"
                                .into(),
                        )
                    })?;
                let (host_session_id, parent_session_id) = self
                    .host_session_of(
                        &session_id,
                        clean_nonempty(input.host_session_id.as_deref()),
                        clean_nonempty(input.parent_session_id.as_deref()),
                    )
                    .await;
                let mut metadata = input
                    .metadata
                    .clone()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| serde_json::json!({}));
                if metadata.get("agent_name").is_none() {
                    if let Some(handle) = identity.handle.clone().or_else(|| {
                        identity
                            .title
                            .as_deref()
                            .and_then(mcp_client::agent_handle::normalize_agent_handle)
                    }) {
                        metadata["agent_name"] = serde_json::json!(handle);
                    }
                }
                let branch = metadata
                    .pointer("/git/branch")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let harness = crate::client_identity::current_client_name();
                // Both are the agent's own words here. One that it gives alone
                // is what it does; sent as both, it reads as what it was asked.
                let summary = clean_nonempty(input.task_summary.as_deref());
                let activity =
                    clean_nonempty(input.current_activity.as_deref()).or_else(|| summary.clone());
                let summary = summary.filter(|summary| Some(summary) != activity.as_ref());
                let conversation_saved = match self.session.as_deref() {
                    Some(session) => session.save_choice(Some(&session_id)).await.save(),
                    None => None,
                };
                let result = self
                    .client
                    .coordination_check_in_v3(mcp_client::CoordinationCheckInParams {
                        workspace_id,
                        project_id,
                        agent_id: target_agent_id,
                        agent_key: clean_nonempty(input.agent_key.as_deref()),
                        session_id: session_id.clone(),
                        host_session_id,
                        parent_session_id,
                        title: identity.title.clone(),
                        role: resolved_role.clone(),
                        aliases: input.aliases.clone().unwrap_or_default(),
                        device_id: clean_nonempty(input.device_id.as_deref())
                            .or(identity.device_id),
                        device_name: identity.device_name,
                        device_os: identity.device_os,
                        harness,
                        transport: Some(identity.transport.to_string()),
                        repo_name,
                        branch,
                        status: status.or_else(|| Some("working".to_string())),
                        current_activity: activity,
                        task_summary: summary,
                        team_visible: input.team_visible,
                        metadata: Some(metadata),
                        conversation_saved,
                    })
                    .await?;
                if let Some(session) = self.session.as_deref() {
                    let payload = result.get("data").unwrap_or(&result);
                    let agent = payload.get("agent").unwrap_or(payload);
                    let returned_title = agent
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    if clear_title && returned_title.is_none() {
                        session.clear_coordination_title().await;
                    }
                    session
                        .set_coordination_identity(
                            agent
                                .get("agent_id")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            returned_title.or(identity.title),
                            agent
                                .get("role")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or(resolved_role),
                        )
                        .await;
                }
                Ok(ToolResult::with_structured(
                    format_check_in(&result, &session_id),
                    result,
                ))
            }
            "agents" => {
                let role = input
                    .role
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|raw| {
                        mcp_client::agent_handle::normalize_canonical_role(raw)
                            .unwrap_or(raw)
                            .to_string()
                    });
                let status = validate_optional_enum(
                    input.status.as_deref(),
                    VALID_AGENT_STATUSES,
                    "status",
                )?;
                let result = self
                    .client
                    .coordination_agents(mcp_client::CoordinationAgentsParams {
                        workspace_id,
                        project_id,
                        include_recent: input.include_recent,
                        include_team: input.include_team,
                        role,
                        device_id: clean_nonempty(input.device_id.as_deref()),
                        status,
                    })
                    .await?;
                let rows = input.limit;
                Ok(ToolResult::with_structured(
                    format_agents(&result, rows),
                    result,
                ))
            }
            "queue" => {
                let workspace_id = workspace_id.ok_or_else(|| {
                    Error::Validation(
                        "workspace_id is required for action=\"queue\" (pass workspace_id or call init first)"
                            .into(),
                    )
                })?;
                // Without another agent's id it asks for its own cards, by the
                // session it calls from: ContextStream knows the agent by that.
                let agent_id = clean_nonempty(input.agent_id.as_deref());
                let session_id = match agent_id {
                    Some(_) => None,
                    None => self.resolve_session_id(input.session_id.as_deref()).await,
                };
                let result = self
                    .client
                    .coordination_queue(workspace_id, agent_id.as_deref(), session_id.as_deref())
                    .await?;
                // What is written to a session is read once that session asks
                // for it: whoever wrote sees that, and it wakes nobody twice.
                let messages = shown_messages(&result);
                let are_read = match &session_id {
                    Some(own) if !messages.is_empty() => self
                        .client
                        .mark_coordination_deliveries(
                            &messages,
                            "acked",
                            Some(workspace_id),
                            None,
                            Some(own),
                        )
                        .await
                        .is_ok(),
                    _ => false,
                };
                Ok(ToolResult::with_structured(
                    format_queue(&result, are_read),
                    result,
                ))
            }
            "inbox" | "list" => {
                let session_id = self.resolve_session_id(input.session_id.as_deref()).await;
                let (identity, saved_agent_id, _, _) =
                    self.resolve_caller_context(None, None).await;
                let after = clean_nonempty(input.after.as_deref());
                let from_a_cursor = after.is_some();
                let result = self
                    .client
                    .coordination_inbox_v3(mcp_client::CoordinationInboxParams {
                        workspace_id,
                        project_id,
                        agent_id: clean_nonempty(input.agent_id.as_deref()).or(saved_agent_id),
                        session_id,
                        host_session_id: clean_nonempty(input.host_session_id.as_deref()),
                        device_id: clean_nonempty(input.device_id.as_deref())
                            .or(identity.device_id),
                        after,
                        limit: input.limit,
                        include_delivered: input.include_delivered,
                    })
                    .await?;
                Ok(ToolResult::with_structured(
                    format_inbox(&result, from_a_cursor),
                    result,
                ))
            }
            "messages" => {
                let session_id = self.resolve_session_id(input.session_id.as_deref()).await;
                let (_, saved_agent_id, _, _) = self.resolve_caller_context(None, None).await;
                let result = self
                    .client
                    .coordination_messages(mcp_client::CoordinationMessagesParams {
                        workspace_id,
                        project_id,
                        agent_id: clean_nonempty(input.agent_id.as_deref()).or(saved_agent_id),
                        session_id,
                        thread_id: clean_nonempty(input.thread_id.as_deref()),
                        role: clean_nonempty(input.role.as_deref()),
                        priority: validate_optional_enum(
                            input.priority.as_deref().or(input.urgency.as_deref()),
                            VALID_PRIORITIES,
                            "priority",
                        )?,
                        state: clean_nonempty(input.state.as_deref()),
                        include_team: input.include_team,
                        mine_only: input.mine_only,
                        after: clean_nonempty(input.after.as_deref()),
                        limit: input.limit,
                    })
                    .await?;
                Ok(ToolResult::with_structured(
                    format_messages(&result),
                    result,
                ))
            }
            "get" => {
                let id = input
                    .id
                    .as_deref()
                    .or(input.notice_id.as_deref())
                    .ok_or_else(|| Error::Validation("id is required for get".into()))?;
                let uuid = match self
                    .coordination_id("get", id, "id", workspace_id, project_id)
                    .await?
                {
                    Lookup::Found(found) => found.id,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                match self.client.get_coordination_item(uuid).await {
                    Ok(result) => Ok(ToolResult::with_structured(
                        format_item(&result, id),
                        result,
                    )),
                    Err(_) => {
                        let result = self
                            .client
                            .get_coordination_notice(uuid, workspace_id)
                            .await?;
                        Ok(ToolResult::with_structured(
                            format_notice(&result, id),
                            result,
                        ))
                    }
                }
            }
            "share" | "send" => {
                let use_v3_endpoint = action == "send" || has_v3_send_fields(&input);
                let title = clean_nonempty(input.subject.as_deref())
                    .or_else(|| clean_nonempty(input.title.as_deref()))
                    .ok_or_else(|| {
                        Error::Validation(format!(
                            "{} is required for {action}",
                            if action == "send" {
                                "subject or title"
                            } else {
                                "title"
                            }
                        ))
                    })?;
                let kind = validate_kind(input.kind.as_deref())?;
                let workspace_id = workspace_id.ok_or_else(|| {
                    Error::Validation(format!(
                        "workspace_id is required for action=\"{action}\" (pass workspace_id explicitly or call init(...) first)"
                    ))
                })?;
                if !use_v3_endpoint && project_id.is_none() {
                    return Err(Error::Validation(if project_not_borrowed {
                        "project_id is required for action=\"share\": the workspace_id you passed is not this session's, so this session's project isn't used. Pass the project_id the share is about.".to_string()
                    } else {
                        "project_id is required for action=\"share\": this session has no project (scope lasts only within the session that called init). Pass the project_id the share is about, or call init with folder_path in this session.".to_string()
                    }));
                }

                let mode = validate_optional_enum(input.mode.as_deref(), VALID_MODES, "mode")?;
                let priority = validate_optional_enum(
                    input.priority.as_deref().or(input.urgency.as_deref()),
                    VALID_PRIORITIES,
                    "priority",
                )?;
                let delivery_strategy = validate_optional_enum(
                    input.delivery_strategy.as_deref(),
                    VALID_DELIVERY_STRATEGIES,
                    "delivery_strategy",
                )?;

                let summary = clean_nonempty(input.body.as_deref())
                    .or_else(|| clean_nonempty(input.summary.as_deref()));

                let mut body = serde_json::json!({
                    "title": title,
                    "summary": summary,
                    "why_it_matters": input.why_it_matters,
                    "kind": kind,
                    "workspace_id": workspace_id,
                    "created_by": "agent",
                });
                if let Some(pid) = project_id {
                    body["project_id"] = serde_json::json!(pid);
                }
                if use_v3_endpoint {
                    body["subject"] = serde_json::json!(title);
                    if let Some(ref text) = summary {
                        body["body"] = serde_json::json!(text);
                    }
                }
                let targets = Self::parse_uuid_list(&input.target_workspace_ids)?;
                if !targets.is_empty() {
                    body["target_workspace_ids"] = serde_json::json!(targets);
                }
                let target_projects = Self::parse_uuid_list(&input.target_project_ids)?;
                if !target_projects.is_empty() {
                    body["target_project_ids"] = serde_json::json!(target_projects);
                }
                if let Some(to) = clean_nonempty(input.to.as_deref()) {
                    body["to"] = serde_json::json!(to);
                }
                if let Some(ref mode) = mode {
                    body["mode"] = serde_json::json!(mode);
                }
                let target_agent_uuids = Self::parse_uuid_list(&input.target_agent_ids)
                    .map_err(|e| Error::Validation(format!("target_agent_ids: {e}")))?;
                if !target_agent_uuids.is_empty() {
                    body["target_agent_ids"] = serde_json::json!(target_agent_uuids);
                }
                if let Some(ref roles) = input.target_roles {
                    if !roles.is_empty() {
                        let normalized: Vec<String> = roles
                            .iter()
                            .map(|r| {
                                mcp_client::agent_handle::normalize_canonical_role(r)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| r.trim().to_ascii_lowercase())
                            })
                            .collect();
                        body["target_roles"] = serde_json::json!(normalized);
                    }
                }
                if let Some(ref dev) = clean_nonempty(input.target_device_id.as_deref()) {
                    body["target_device_id"] = serde_json::json!(dev);
                }
                if let Some(include_team) = input.include_team {
                    body["include_team"] = serde_json::json!(include_team);
                }
                if let Some(ref priority) = priority {
                    body["priority"] = serde_json::json!(priority);
                    body["urgency"] = serde_json::json!(priority);
                }
                if let Some(ref strategy) = delivery_strategy {
                    body["delivery_strategy"] = serde_json::json!(strategy);
                }
                if let Some(ref parent_id) = clean_nonempty(input.parent_id.as_deref()) {
                    body["parent_id"] = serde_json::json!(parent_id);
                }
                if let Some(ref thread_id) = clean_nonempty(input.thread_id.as_deref()) {
                    body["thread_id"] = serde_json::json!(thread_id);
                }
                if let Some(ref expires_at) = clean_nonempty(input.expires_at.as_deref()) {
                    body["expires_at"] = serde_json::json!(expires_at);
                }
                if use_v3_endpoint {
                    let msg_id = clean_nonempty(input.client_msg_id.as_deref())
                        .unwrap_or_else(|| Uuid::new_v4().to_string());
                    body["client_msg_id"] = serde_json::json!(msg_id);
                }

                // Sender identity so replies return to this session across devices.
                let sender = self.resolve_session_id(input.session_id.as_deref()).await;
                if let Some(ref session_id) = sender {
                    body["session_id"] = serde_json::json!(session_id);
                    if use_v3_endpoint {
                        body["from_session_id"] = serde_json::json!(session_id);
                    }
                }
                if use_v3_endpoint {
                    let (identity, saved_agent_id, _, _) =
                        self.resolve_caller_context(None, None).await;
                    if let Some(aid) = clean_nonempty(input.agent_id.as_deref()).or(saved_agent_id)
                    {
                        body["from_agent_id"] = serde_json::json!(aid);
                    }
                    if let Some(from_title) = identity.title {
                        body["from_title"] = serde_json::json!(from_title);
                    }
                    if let Some(dev_id) = identity.device_id {
                        body["from_device_id"] = serde_json::json!(dev_id);
                    }
                    if let Some(dev_name) = identity.device_name {
                        body["from_device_name"] = serde_json::json!(dev_name);
                    }
                    if let Some(harness) = crate::client_identity::current_client_name() {
                        body["from_harness"] = serde_json::json!(harness);
                    }
                }

                let result = if use_v3_endpoint {
                    self.client.coordination_send_message(body).await?
                } else {
                    self.client.coordination_share(body).await?
                };
                Ok(ToolResult::with_structured(
                    format_share(&result, &title),
                    result,
                ))
            }
            "route_preview" => {
                let workspace_id = workspace_id.ok_or_else(|| {
                    Error::Validation(
                        "workspace_id is required for action=\"route_preview\" (pass workspace_id or call init first)"
                            .into(),
                    )
                })?;
                let mut body = serde_json::json!({
                    "workspace_id": workspace_id,
                });
                if let Some(pid) = project_id {
                    body["project_id"] = serde_json::json!(pid);
                }
                if let Some(mode) =
                    validate_optional_enum(input.mode.as_deref(), VALID_MODES, "mode")?
                {
                    body["mode"] = serde_json::json!(mode);
                }
                if let Some(to) = clean_nonempty(input.to.as_deref()) {
                    body["to"] = serde_json::json!(to);
                }
                if let Some(ref roles) = input.target_roles {
                    if !roles.is_empty() {
                        body["target_roles"] = serde_json::json!(roles);
                    }
                }
                let target_agent_uuids = Self::parse_uuid_list(&input.target_agent_ids)
                    .map_err(|e| Error::Validation(format!("target_agent_ids: {e}")))?;
                if !target_agent_uuids.is_empty() {
                    body["target_agent_ids"] = serde_json::json!(target_agent_uuids);
                }
                if let Some(include_team) = input.include_team {
                    body["include_team"] = serde_json::json!(include_team);
                }
                if let Some(subject) = clean_nonempty(input.subject.as_deref())
                    .or_else(|| clean_nonempty(input.title.as_deref()))
                {
                    body["subject"] = serde_json::json!(subject);
                    body["title"] = serde_json::json!(subject);
                }
                if let Some(text) = clean_nonempty(input.body.as_deref())
                    .or_else(|| clean_nonempty(input.summary.as_deref()))
                {
                    body["body"] = serde_json::json!(text);
                    body["summary"] = serde_json::json!(text);
                }
                if let Some(why) = clean_nonempty(input.why_it_matters.as_deref()) {
                    body["why_it_matters"] = serde_json::json!(why);
                }
                let result = self.client.coordination_route_preview(body).await?;
                Ok(ToolResult::with_structured(
                    format_route_preview(&result),
                    result,
                ))
            }
            "read" => {
                let notice_id = input
                    .notice_id
                    .or(input.id)
                    .ok_or_else(|| Error::Validation("notice_id is required for read".into()))?;
                let uuid = match self
                    .coordination_id("read", &notice_id, "notice_id", workspace_id, project_id)
                    .await?
                {
                    Lookup::Found(found) => found.id,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let session_id = self.resolve_session_id(input.session_id.as_deref()).await;
                let (identity, _, _, _) = self.resolve_caller_context(None, None).await;
                let result = self
                    .client
                    .mark_coordination_notice_read(
                        &uuid.to_string(),
                        workspace_id,
                        identity.device_id.as_deref(),
                        session_id.as_deref(),
                    )
                    .await
                    .map_err(|e| not_this_sessions_notice(&notice_id, e))?;
                Ok(ToolResult::with_structured(
                    format!("Marked coordination notice {notice_id} as read (still open until acked or dismissed)."),
                    result,
                ))
            }
            "ack" => {
                let notice_id = input
                    .notice_id
                    .or(input.id)
                    .ok_or_else(|| Error::Validation("notice_id is required for ack".into()))?;
                let uuid = match self
                    .coordination_id("ack", &notice_id, "notice_id", workspace_id, project_id)
                    .await?
                {
                    Lookup::Found(found) => found.id,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let result = match self
                    .client
                    .ack_coordination_notice(uuid, workspace_id)
                    .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        return self
                            .notices_about_item(
                                NoticeVerb::Ack,
                                &notice_id,
                                uuid,
                                workspace_id,
                                project_id,
                                input.session_id.as_deref(),
                                error,
                            )
                            .await
                    }
                };
                Ok(ToolResult::with_structured(
                    format!("Acked coordination notice {notice_id}"),
                    result,
                ))
            }
            "reply" => {
                let notice_id = input
                    .notice_id
                    .or(input.id)
                    .ok_or_else(|| Error::Validation("notice_id is required for reply".into()))?;
                let uuid = match self
                    .coordination_id("reply", &notice_id, "notice_id", workspace_id, project_id)
                    .await?
                {
                    Lookup::Found(found) => found.id,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let message = input
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .ok_or_else(|| Error::Validation("message is required for reply".into()))?;
                let length = message.chars().count();
                if length > REPLY_MAX_CHARS {
                    return Err(Error::refused(
                        mcp_types::ValidationReason::InvalidValue,
                        format!(
                            "`message` is {length} characters; a reply takes at most {REPLY_MAX_CHARS}, and the notice line it becomes shows the first 600. Shorten it, or put the details in a share: coordination(action=\"share\", to=..., title=..., summary=...)."
                        ),
                    ));
                }
                let result = self
                    .client
                    .reply_coordination_notice(uuid, message, workspace_id)
                    .await
                    .map_err(|e| match e {
                        // The share behind the notice named no sending session.
                        Error::Http { status: 400, ref message, .. }
                            if message.contains("no origin session") =>
                        {
                            Error::refused(
                                mcp_types::ValidationReason::InvalidValue,
                                format!(
                                    "`notice_id` {notice_id} can't take a reply: the share it came from didn't name its sender's session. Ack it with coordination(action=\"ack\", notice_id=\"{notice_id}\"), and answer the sender with coordination(action=\"share\", to=\"<their agent name>\", title=..., summary=...). Shares that pass session_id can be replied to."
                                ),
                            )
                        }
                        other => not_this_sessions_notice(&notice_id, other),
                    })?;
                Ok(ToolResult::with_structured(
                    format_reply(&result, &notice_id),
                    result,
                ))
            }
            "dismiss" => {
                let notice_id = input
                    .notice_id
                    .or(input.id)
                    .ok_or_else(|| Error::Validation("notice_id is required for dismiss".into()))?;
                let uuid = match self
                    .coordination_id("dismiss", &notice_id, "notice_id", workspace_id, project_id)
                    .await?
                {
                    Lookup::Found(found) => found.id,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let result = match self
                    .client
                    .dismiss_coordination_notice(uuid, workspace_id)
                    .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        return self
                            .notices_about_item(
                                NoticeVerb::Dismiss,
                                &notice_id,
                                uuid,
                                workspace_id,
                                project_id,
                                input.session_id.as_deref(),
                                error,
                            )
                            .await
                    }
                };
                Ok(ToolResult::with_structured(
                    format!("Dismissed coordination notice {notice_id}"),
                    result,
                ))
            }
            "settings" => {
                let update_ws = input.enabled.is_some() || has_v3_workspace_settings(&input);
                let update_prefs = has_member_preferences(&input);
                if !update_ws && !update_prefs {
                    let result = self
                        .client
                        .get_coordination_settings(workspace_id, project_id)
                        .await?;
                    return Ok(ToolResult::with_structured(
                        format_settings(&result),
                        result,
                    ));
                }

                // Validate enums before sending any mutation.
                let team_scope = validate_optional_enum(
                    input.team_scope.as_deref(),
                    VALID_TEAM_SCOPES,
                    "team_scope",
                )?;
                let broadcast_permission = validate_optional_enum(
                    input.broadcast_permission.as_deref(),
                    VALID_BROADCAST_PERMISSIONS,
                    "broadcast_permission",
                )?;
                let visibility_level = validate_optional_enum(
                    input.visibility_level.as_deref(),
                    VALID_VISIBILITY_LEVELS,
                    "visibility_level",
                )?;
                let receive_from = validate_optional_enum(
                    input.receive_from.as_deref(),
                    VALID_RECEIVE_FROM,
                    "receive_from",
                )?;

                let mut last_result: Option<Value> = None;
                if update_ws {
                    if let (Some(enabled), false) =
                        (input.enabled, has_v3_workspace_settings(&input))
                    {
                        last_result = Some(
                            self.client
                                .update_coordination_settings(
                                    workspace_id,
                                    if explicit_project_id {
                                        project_id
                                    } else {
                                        None
                                    },
                                    enabled,
                                )
                                .await?,
                        );
                    } else {
                        let mut body = serde_json::json!({});
                        if let Some(ws) = workspace_id {
                            body["workspace_id"] = serde_json::json!(ws);
                        }
                        // Never silently borrow session project_id onto workspace-level
                        // team policy updates: backend writes to project.settings when
                        // project_id is present, whereas team policy lives on workspace.
                        if let Some(v) = input.enabled {
                            body["enabled"] = serde_json::json!(v);
                        }
                        if let Some(v) = input.team_coordination_enabled {
                            body["team_coordination_enabled"] = serde_json::json!(v);
                        }
                        if let Some(ref v) = team_scope {
                            body["team_scope"] = serde_json::json!(v);
                        }
                        if let Some(v) = input.allow_cross_member_discovery {
                            body["allow_cross_member_discovery"] = serde_json::json!(v);
                        }
                        if let Some(v) = input.allow_cross_member_messaging {
                            body["allow_cross_member_messaging"] = serde_json::json!(v);
                        }
                        if let Some(v) = input.allow_cross_member_role_routing {
                            body["allow_cross_member_role_routing"] = serde_json::json!(v);
                        }
                        if let Some(v) = input.allow_cross_member_broadcast {
                            body["allow_cross_member_broadcast"] = serde_json::json!(v);
                        }
                        if let Some(ref v) = broadcast_permission {
                            body["broadcast_permission"] = serde_json::json!(v);
                        }
                        if let Some(v) = input.bison_routing_enabled {
                            body["bison_routing_enabled"] = serde_json::json!(v);
                        }
                        if let Some(v) = input.bison_cross_member_routing {
                            body["bison_cross_member_routing"] = serde_json::json!(v);
                        }
                        if let Some(v) = input.default_member_opt_in {
                            body["default_member_opt_in"] = serde_json::json!(v);
                        }
                        last_result =
                            Some(self.client.update_coordination_settings_v3(body).await?);
                    }
                }
                if update_prefs {
                    let mut prefs = serde_json::json!({});
                    if let Some(ws) = workspace_id {
                        prefs["workspace_id"] = serde_json::json!(ws);
                    }
                    if let Some(v) = input.member_opt_in {
                        prefs["opted_in"] = serde_json::json!(v);
                        prefs["member_opt_in"] = serde_json::json!(v);
                    }
                    if let Some(ref v) = visibility_level {
                        prefs["visibility_level"] = serde_json::json!(v);
                    }
                    if let Some(ref v) = receive_from {
                        prefs["receive_from"] = serde_json::json!(v);
                    }
                    if let Some(v) = input.default_agent_team_visible {
                        prefs["default_agent_team_visible"] = serde_json::json!(v);
                    }
                    if let Some(v) = input.expose_device_name {
                        prefs["expose_device_name"] = serde_json::json!(v);
                    }
                    if let Some(v) = input.expose_activity_summary {
                        prefs["expose_activity_summary"] = serde_json::json!(v);
                    }
                    let pref_result = self.client.update_coordination_preferences(prefs).await?;
                    last_result = Some(match last_result {
                        Some(ws_res) => serde_json::json!({
                            "settings": ws_res,
                            "preferences": pref_result,
                        }),
                        None => pref_result,
                    });
                }
                let result = last_result.unwrap_or_else(|| serde_json::json!({}));
                Ok(ToolResult::with_structured(
                    format_settings(&result),
                    result,
                ))
            }
            _ => Err(Error::Validation(format!(
                "Unknown action: {}. Available: {}",
                action,
                VALID_ACTIONS.join(", ")
            ))),
        }
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "coordination".to_string(),
            title: "Cross-Device & Team Agent Coordination".to_string(),
            description: "Talk to other live agents, across devices, projects and opted-in teammates: agents (who is there), set_title, send (direct, role, smart or broadcast), share (a durable item such as a changed API contract or a constraint), queue (what people wrote to you on the Agent Hub, and the cards they gave you, in order), inbox, messages, get, reply, ack, dismiss, settings. When [COORDINATION] appears, read it before you go on, then ack or reply. Not a handoff of work (entity kind=handoff) and not a bundle (capsule). Transcripts stay with their owner."
                .to_string(),
            category: ToolCategory::Memory,
            annotations: ToolAnnotations::destructive(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Coordinate live agents across devices, workspaces, projects, and opted-in teams. Not a handoff.")
            .string_enum("action", "", VALID_ACTIONS, true)
            .uuid(
                "workspace_id",
                "UUID",
                false,
            )
            .uuid(
                "project_id",
                "UUID, default this session's. share needs a project; send also works for a whole workspace",
                false,
            )
            .string(
                "session_id",
                "Yours, so that replies reach you; default the active session",
                false,
            )
            .string(
                "host_session_id",
                "The editor's session id",
                false,
            )
            .string(
                "parent_session_id",
                "For subagents",
                false,
            )
            .string(
                "agent_id",
                "",
                false,
            )
            .string(
                "agent_key",
                "Stable key across reconnects",
                false,
            )
            .string("task_summary", "What you are working on", false)
            .string("current_activity", "What you are doing now, in a few words", false)
            .object(
                "metadata",
                "check_in: evidence, e.g. {\"git\": {\"branch\", \"commit\"}}",
                false,
            )
            .string(
                "id",
                "get: the id, or its first 8+ characters",
                false,
            )
            .string(
                "notice_id",
                "read, ack, reply, dismiss: the id, or its first 8+ characters",
                false,
            )
            .integer("limit", "", false)
            .string(
                "message",
                "reply: the text, at most 2,000 characters",
                false,
            )
            .string(
                "title",
                "Your title (set_title, e.g. \"Lead Architect\"), or the shared item's",
                false,
            )
            .string("subject", "For send", false)
            .string(
                "role",
                "orchestrator, facilitator, designer, architect, product, researcher, engineer, reviewer, qa, devops, security or general",
                false,
            )
            .array(
                "aliases",
                "Other names that reach this agent",
                "string",
                false,
            )
            .string_enum(
                "status",
                "Your presence",
                VALID_AGENT_STATUSES,
                false,
            )
            .boolean(
                "team_visible",
                "Teammates may find this agent",
                false,
            )
            .string(
                "to",
                "An agent's title, role, session id or agent id",
                false,
            )
            .string_enum(
                "mode",
                "send: direct (one agent), role, smart (routed by what each agent does) or broadcast",
                VALID_MODES,
                false,
            )
            .array(
                "target_agent_ids",
                "For mode=direct",
                "string",
                false,
            )
            .array(
                "target_roles",
                "For mode=role, e.g. [\"architect\"]",
                "string",
                false,
            )
            .string(
                "target_device_id",
                "",
                false,
            )
            .string(
                "device_id",
                "",
                false,
            )
            .boolean(
                "include_team",
                "Also opted-in teammates' agents",
                false,
            )
            .boolean(
                "include_recent",
                "agents: also those offline by now",
                false,
            )
            .boolean(
                "include_delivered",
                "inbox: also notices delivered but not acked",
                false,
            )
            .boolean(
                "mine_only",
                "messages: only those to or from your agents",
                false,
            )
            .string("summary", "share: what others must know", false)
            .string("body", "send, route_preview: the message", false)
            .string(
                "why_it_matters",
                "share: why others need it",
                false,
            )
            .string_enum(
                "kind",
                "share: default knowledge",
                VALID_KINDS,
                false,
            )
            .string_enum(
                "priority",
                "",
                VALID_PRIORITIES,
                false,
            )
            .string_enum(
                "urgency",
                "Same as priority",
                VALID_PRIORITIES,
                false,
            )
            .string_enum(
                "delivery_strategy",
                "",
                VALID_DELIVERY_STRATEGIES,
                false,
            )
            .string("parent_id", "send: the message it answers", false)
            .string("thread_id", "", false)
            .string("client_msg_id", "send: reuse to retry safely", false)
            .string("expires_at", "RFC 3339", false)
            .string("after", "Cursor of the last inbox or messages page", false)
            .string("filter", "For messages", false)
            .string("state", "Filter: queued, pending, delivered, read, acked, replied, dismissed, expired or failed", false)
            .array(
                "target_workspace_ids",
                "share: workspaces it should reach",
                "string",
                false,
            )
            .array(
                "target_project_ids",
                "share: projects it should reach",
                "string",
                false,
            )
            .boolean(
                "enabled",
                "settings: coordination on or off",
                false,
            )
            .boolean(
                "team_coordination_enabled",
                "settings, admin",
                false,
            )
            .string_enum(
                "team_scope",
                "settings, admin",
                VALID_TEAM_SCOPES,
                false,
            )
            .boolean(
                "allow_cross_member_discovery",
                "settings, admin",
                false,
            )
            .boolean(
                "allow_cross_member_messaging",
                "settings, admin",
                false,
            )
            .boolean(
                "allow_cross_member_role_routing",
                "settings, admin",
                false,
            )
            .boolean(
                "allow_cross_member_broadcast",
                "settings, admin",
                false,
            )
            .string_enum(
                "broadcast_permission",
                "settings, admin",
                VALID_BROADCAST_PERMISSIONS,
                false,
            )
            .boolean(
                "bison_routing_enabled",
                "settings, admin: smart routing",
                false,
            )
            .boolean(
                "bison_cross_member_routing",
                "settings, admin",
                false,
            )
            .boolean(
                "default_member_opt_in",
                "settings, admin",
                false,
            )
            .boolean(
                "member_opt_in",
                "settings, yours",
                false,
            )
            .string_enum(
                "visibility_level",
                "settings, yours",
                VALID_VISIBILITY_LEVELS,
                false,
            )
            .string_enum(
                "receive_from",
                "settings, yours",
                VALID_RECEIVE_FROM,
                false,
            )
            .boolean(
                "default_agent_team_visible",
                "settings, yours",
                false,
            )
            .boolean(
                "expose_device_name",
                "settings, yours",
                false,
            )
            .boolean(
                "expose_activity_summary",
                "settings, yours",
                false,
            )
            .build()
    }
}

pub fn inbox_payload(inbox: &Value) -> &Value {
    inbox.get("data").unwrap_or(inbox)
}

pub fn inbox_notices(inbox: &Value) -> &[Value] {
    inbox_payload(inbox)
        .get("notices")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn coordination_id(value: &Value) -> Option<&str> {
    let payload = value.get("data").unwrap_or(value);
    payload.get("id").and_then(Value::as_str)
}

/// Validate a `kind` for `share`; `None` defaults to [`DEFAULT_KIND`].
pub fn validate_kind(kind: Option<&str>) -> Result<String> {
    let kind = kind.map(str::trim).filter(|value| !value.is_empty());
    match kind {
        None => Ok(DEFAULT_KIND.to_string()),
        Some(value) => {
            let normalized = value.to_ascii_lowercase();
            if VALID_KINDS.contains(&normalized.as_str()) {
                Ok(normalized)
            } else {
                Err(Error::Validation(format!(
                    "Invalid coordination kind '{value}'. Use one of: {}",
                    VALID_KINDS.join(", ")
                )))
            }
        }
    }
}

fn notice_project_id(notice: &Value) -> Option<Uuid> {
    ["from_project_id", "project_id", "source_project_id"]
        .iter()
        .find_map(|field| notice.get(*field).and_then(Value::as_str))
        .and_then(|raw| Uuid::parse_str(raw).ok())
}

/// Extract the notice ids that `format_coordination_notices` rendered (up to
/// `limit`), for two-phase `delivered` confirmation after model emission.
/// Supports both JSON notice objects and pre-formatted `[COORDINATION]` strings
/// (as returned inline by `POST /api/v1/session/init`).
pub fn inbox_notice_ids(inbox: &Value, limit: usize) -> Vec<String> {
    let limit = limit.max(1);
    let mut ids = Vec::new();
    for notice in inbox_notices(inbox).iter().take(limit) {
        if let Some(line) = notice.as_str() {
            for id in extract_notice_ids_from_text(line) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            continue;
        }
        if let Some(id) = notice
            .get("id")
            .or_else(|| notice.get("notice_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

/// Extract notice ids referenced by `notice_id="..."` in rendered text.
pub fn extract_notice_ids_from_text(text: &str) -> Vec<String> {
    const MARKER: &str = "notice_id=\"";
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find(MARKER) {
        let after = &rest[pos + MARKER.len()..];
        let Some(end) = after.find('"') else {
            break;
        };
        let id = after[..end].trim();
        if !id.is_empty() && !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_string());
        }
        rest = &after[end + 1..];
    }
    ids
}

/// A text field of a notice. A row of an inbox holds subject, body and why
/// itself; a notice read by its id holds them in its metadata.
fn notice_field<'a>(notice: &'a Value, field: &str) -> Option<&'a str> {
    [Some(notice), notice.get("metadata")]
        .into_iter()
        .flatten()
        .find_map(|holder| {
            holder
                .get(field)?
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
}

/// All that a notice says, on one line: subject, body and why it matters.
/// Its `reason` is made of the same three, but the API ends it after 1,200
/// characters without a word. `None` when the notice has no reason, or one
/// that says something else.
fn whole_reason(notice: &Value) -> Option<String> {
    let reason = display_title::one_line(notice_field(notice, "reason")?);
    let part = |field: &str| {
        notice_field(notice, field)
            .map(display_title::one_line)
            .unwrap_or_default()
    };
    let (subject, body, why) = (part("subject"), part("body"), part("why_it_matters"));
    let mut whole = if subject.is_empty() {
        body
    } else if body.is_empty() || body.eq_ignore_ascii_case(&subject) {
        subject
    } else {
        format!("{subject} — {body}")
    };
    if !why.is_empty() && !whole.to_lowercase().contains(&why.to_lowercase()) {
        whole = format!("{whole} ({why})");
    }
    whole.starts_with(&reason).then_some(whole)
}

/// Who a notice is from, by the name it is known by.
fn notice_sender(notice: &Value) -> Option<&str> {
    [
        "/sender/agent_title",
        "/from_agent_title",
        "/from_title",
        "/sender/owner_name",
    ]
    .into_iter()
    .find_map(|at| {
        notice
            .pointer(at)?
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    })
}

/// Who typed a notice, where that was a person who was signed in to
/// ContextStream: the API marks this agent's copy itself, and a sender cannot.
/// An agent takes an answer from its user, whose other agents write to it as
/// well. It does not know its user's name, and takes whoever has one for
/// somebody else.
fn typed_by(notice: &Value) -> Option<String> {
    let is_typed = notice.pointer("/metadata/by_person") == Some(&Value::Bool(true))
        && matches!(
            notice.pointer("/metadata/source").and_then(Value::as_str),
            Some("message_v3" | "reply")
        );
    if !is_typed {
        return None;
    }
    let writer = notice.pointer("/sender/user_id").and_then(Value::as_str);
    let is_its_user =
        writer.is_some() && writer == notice.get("to_user_id").and_then(Value::as_str);
    let name = notice
        .pointer("/sender/owner_name")
        .and_then(Value::as_str)
        .map(display_title::one_line)
        .filter(|name| !name.is_empty());
    let who = match name {
        _ if is_its_user => "Your user".to_string(),
        Some(name) => format!("{name}, a teammate of your user,"),
        None => "A teammate of your user".to_string(),
    };
    Some(format!(
        "{who} wrote to you on the Agent Hub, signed in to ContextStream: "
    ))
}

/// One notice as its `[COORDINATION]` line: what it says, then the call that
/// acknowledges it. `None` for an empty line of the API's.
fn notice_line(notice: &Value, current_project_id: Option<Uuid>) -> Option<String> {
    // Live backend `POST /api/v1/session/init` returns `coordination_notices: Vec<String>`
    // (pre-formatted `[COORDINATION] ...` lines). Emit those as they are, each
    // on its one line, rather than falling back to `"shared context"`.
    if let Some(line) = notice.as_str() {
        let line = display_title::one_line(line);
        return match line.as_str() {
            "" => None,
            line if line.starts_with("[COORDINATION]") => Some(line.to_string()),
            line => Some(format!("[COORDINATION] {line}")),
        };
    }
    let raw_reason = notice
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            notice
                .get("subject")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        })
        .or_else(|| {
            notice
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        })
        .unwrap_or("shared context");
    let is_direct = notice
        .get("direct")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sender = notice
        .pointer("/sender/agent_title")
        .or_else(|| notice.get("from_title"))
        .or_else(|| notice.pointer("/sender/owner_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let reason_owned: String;
    let reason = if let Some(who) = typed_by(notice) {
        reason_owned = format!("{who}{raw_reason}");
        reason_owned.as_str()
    } else if is_direct || sender.is_some() {
        let mut prefix = String::new();
        if is_direct {
            prefix.push_str("[direct] ");
        }
        if let Some(from) = sender {
            if !raw_reason.contains(from) {
                prefix.push_str(&format!("from {from}: "));
            }
        }
        reason_owned = format!("{prefix}{raw_reason}");
        reason_owned.as_str()
    } else {
        raw_reason
    };
    let id = notice
        .get("id")
        .or_else(|| notice.get("notice_id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let other_project = match (notice_project_id(notice), current_project_id) {
        (Some(from), Some(current)) => from != current,
        (Some(_), None) => false,
        (None, _) => false,
    };
    Some(crate::notices::coordination_notice_line(
        reason,
        id,
        other_project,
        notice
            .get("urgency")
            .or_else(|| notice.get("priority"))
            .and_then(Value::as_str),
    ))
}

/// How many notices the API says are waiting, the returned ones included.
fn pending_notices(payload: &Value) -> Option<usize> {
    payload
        .get("total_pending")
        .or_else(|| payload.get("pending_count"))
        .or_else(|| payload.get("total_unread"))
        .and_then(Value::as_u64)
        .and_then(|pending| usize::try_from(pending).ok())
}

fn is_truncated(payload: &Value) -> bool {
    payload
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// A notice as the inbox lists it: what it says within the next share, then,
/// whole whatever the share, the item it is about, the day it was sent, how
/// urgent it is, and the call that acknowledges it.
fn inbox_notice_line(notice: &Value, shares: &mut Shares) -> Option<String> {
    let mut notice = notice.clone();
    if let Some(whole) = whole_reason(&notice) {
        notice["reason"] = Value::String(whole);
    }
    let line = notice_line(&notice, None)?;
    let (says, call) = match line.rfind(crate::notices::COORDINATION_ACK) {
        Some(at) => line.split_at(at),
        None => (line.as_str(), ""),
    };
    let (says, urgency) = match says.rfind(crate::notices::COORDINATION_URGENCY) {
        Some(at) if says.ends_with(')') && !call.is_empty() => says.split_at(at),
        _ => (says, ""),
    };
    let about: Vec<String> = [
        notice
            .get("item_id")
            .and_then(Value::as_str)
            .map(|item| format!("item {}", display_title::one_line(item))),
        notice
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(day)
            .map(|day| format!("sent {day}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let about = if about.is_empty() {
        String::new()
    } else {
        format!(" ({})", about.join(", "))
    };
    Some(format!("{}{about}{urgency}{call}", shares.line(says)))
}

/// Render `[COORDINATION]` lines for an inbox payload.
///
/// * At most `limit` notices are rendered; the rest collapse into a
///   `… N more` trailer (using `total_pending` / `pending_count` when reported).
/// * Notices from another project are prefixed `[other project]`.
/// * The lines only *describe* the manual ack call. Nothing here (or in any
///   caller) acks a notice automatically.
pub fn format_coordination_notices(
    inbox: &Value,
    current_project_id: Option<Uuid>,
    limit: usize,
) -> String {
    let payload = inbox_payload(inbox);
    let notices = inbox_notices(inbox);
    if notices.is_empty() {
        return String::new();
    }
    let limit = limit.max(1);
    let mut text = String::new();
    for line in notices
        .iter()
        .take(limit)
        .filter_map(|notice| notice_line(notice, current_project_id))
    {
        text.push_str(&line);
        text.push('\n');
    }
    let shown = notices.len().min(limit);
    let remaining = match pending_notices(payload) {
        Some(total) if total > shown => total - shown,
        _ if notices.len() > shown => notices.len() - shown,
        _ if is_truncated(payload) => 1,
        _ => 0,
    };
    if remaining > 0 {
        text.push_str(&crate::notices::coordination_more_line(remaining));
        text.push('\n');
    }
    text
}

/// How much an inbox shows of what its notices say, all of them together.
const INBOX_NOTICE_CHARS: usize = 12_000;
/// How much an inbox shows of what its items say, all of them together.
const INBOX_ITEM_CHARS: usize = 18_000;
/// The least and the most one notice or item shows of what it says.
const INBOX_ROW_CHARS: (usize, usize) = (240, 1_200);

/// An inbox as its text: every notice with the call that acknowledges it, and
/// every item with what it says. The text used to name five notices and send
/// the reader back to this same call for the others, and it cut long items
/// without a word; the whole of both stood only in the fields, which are often
/// more than a client shows.
fn format_inbox(result: &Value, from_a_cursor: bool) -> String {
    let data = inbox_payload(result);
    let notices = inbox_notices(result);
    let items = data
        .get("items")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let mut text = format!(
        "Coordination inbox: {} notice(s), {items} item(s).",
        notices.len()
    );
    let (least, most) = INBOX_ROW_CHARS;
    let mut shares = Shares::new(INBOX_NOTICE_CHARS, notices.len(), least, most);
    for notice in notices {
        if let Some(line) = inbox_notice_line(notice, &mut shares) {
            text.push('\n');
            text.push_str(&line);
        }
    }
    if shares.cut_any() {
        text.push('\n');
        text.push_str(crate::notices::COORDINATION_CUT_LINE);
    }
    // The API counts every notice that waits, whatever the cursor; a listed
    // one that was already read is not among them.
    let waiting = |notice: &&Value| {
        !matches!(
            notice.get("status").and_then(Value::as_str),
            Some("read" | "acked" | "dismissed" | "replied")
        )
    };
    let listed = notices.iter().filter(waiting).count();
    let unlisted = pending_notices(data).map_or(0, |pending| pending.saturating_sub(listed));
    if unlisted > 0 || is_truncated(data) {
        let more = match unlisted {
            0 => "More".to_string(),
            1 => "1 more notice is pending:".to_string(),
            count => format!("{count} more"),
        };
        let more = if unlisted == 1 {
            more
        } else {
            format!("{more} notices are pending:")
        };
        let way = if from_a_cursor {
            "this call without `after` lists the older ones, and with the cursor below the newer ones."
        } else {
            "a higher limit, or this call again after these are acknowledged, lists them."
        };
        text.push_str(&format!("\n[COORDINATION] {more} {way}"));
    }
    // The items themselves: over stdio the count was all an agent saw (#377).
    let item_lines = coordination_item_lines(data);
    if !item_lines.is_empty() {
        text.push_str("\nItems:\n");
        text.push_str(&item_lines);
    }
    if let Some(next_after) = data.get("next_after").and_then(json_cursor_string) {
        text.push_str(&format!("\nCursor: after=\"{next_after}\""));
    }
    text
}

fn json_cursor_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// One line per coordination item: id, kind, title, day, who shared it, then
/// what it says and why that matters (#377). A cut says how much is shown, and
/// the last line names the call that returns an item whole.
fn coordination_item_lines(data: &Value) -> String {
    let Some(items) = data.get("items").and_then(Value::as_array) else {
        return String::new();
    };
    if items.is_empty() {
        return String::new();
    }
    let field = |item: &Value, key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let (least, most) = INBOX_ROW_CHARS;
    let mut shares = Shares::new(INBOX_ITEM_CHARS, items.len(), least, most);
    let mut lines: Vec<String> = Vec::with_capacity(items.len() + 1);
    for item in items {
        let mut line = format!(
            "- {} [{}] {}",
            field(item, "id").unwrap_or_else(|| "?".to_string()),
            field(item, "kind").unwrap_or_else(|| "item".to_string()),
            cut_line(&field(item, "title").unwrap_or_default(), 200)
        );
        let says: Vec<String> = [
            field(item, "summary"),
            field(item, "why_it_matters").map(|why| format!("Why it matters: {why}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        if says.is_empty() {
            shares.took(0);
        } else {
            line.push_str(&format!(" — {}", shares.line(&says.join(" "))));
        }
        let from: Vec<String> = [
            field(item, "created_by")
                .map(|from| format!("from {}", display_title::one_line(&from))),
            item.get("created_at")
                .and_then(Value::as_str)
                .and_then(day)
                .map(str::to_string),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !from.is_empty() {
            line.push_str(&format!(" ({})", from.join(", ")));
        }
        lines.push(line);
    }
    if shares.cut_any() {
        lines.push(
            "A cut item shows whole with coordination(action=\"get\", id=\"<item id>\")."
                .to_string(),
        );
    }
    lines.join("\n")
}

fn format_share(result: &Value, title: &str) -> String {
    let payload = result.get("data").unwrap_or(result);
    let msg_id = payload
        .pointer("/message/id")
        .and_then(Value::as_str)
        .or_else(|| coordination_id(result));
    let shared = match msg_id {
        Some(id) => format!("Shared coordination item {id} ({title})."),
        None => format!("Shared coordination item ({title})."),
    };

    // Coordination v3 delivery & Bison routing summary.
    let mut parts = vec![shared];
    if let Some(deliveries) = payload.get("deliveries").and_then(Value::as_array) {
        if deliveries.is_empty() {
            // The API refuses a message to agents that fits none; what reaches
            // nobody all the same waits for nobody.
            parts.push("It reached no agent: nobody it is for is here now.".to_string());
        } else {
            let recipients: Vec<String> = deliveries
                .iter()
                .take(8)
                .map(|d| {
                    let label = d
                        .get("recipient_label")
                        .and_then(Value::as_str)
                        .or_else(|| d.get("recipient_agent_id").and_then(Value::as_str))
                        .unwrap_or("agent");
                    let state = d.get("state").and_then(Value::as_str).unwrap_or("queued");
                    let dev = d
                        .get("device_name")
                        .and_then(Value::as_str)
                        .map(|n| format!("@{n}"))
                        .unwrap_or_default();
                    format!("{label}{dev} [{state}]")
                })
                .collect();
            let extra = if deliveries.len() > 8 {
                format!(" (+{} more)", deliveries.len() - 8)
            } else {
                String::new()
            };
            parts.push(format!(
                "Routed to {} recipient(s): {}{extra}.",
                deliveries.len(),
                recipients.join(", ")
            ));
        }
        if let Some(routing) = payload.get("routing") {
            let used_bison = routing
                .get("used_bison")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(reason) = routing
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let prefix = if used_bison {
                    "Bison routing"
                } else {
                    "Routing"
                };
                parts.push(format!("{prefix}: {}.", one_line(reason, 160)));
            }
        }
        parts.push("This is not a handoff.".to_string());
        return parts.join(" ");
    }

    // Legacy v2 delivery summary (#310): a share that names an agent says whether that agent got it.
    let delivery = payload.get("delivery").and_then(|delivery| {
        Some((
            delivery.get("to")?.as_str()?,
            delivery.get("live_sessions").and_then(Value::as_u64),
        ))
    });
    let addressed = match delivery {
        None => String::new(),
        Some((to, Some(0))) => format!(
            " No live agent named \"{to}\" right now; it reaches that agent if it checks in within 24 hours. An agent's name is its CONTEXTSTREAM_AGENT_NAME, CONTEXTSTREAM_AGENT_TITLE, or its agent-<name> folder."
        ),
        Some((to, Some(live))) => format!(
            " Delivered to {live} live session(s) of {to}: shown at their next tool call (with hooks) or their next context() or inbox."
        ),
        Some((to, None)) => format!(" Addressed to {to}; delivering in the background."),
    };
    format!("{}{addressed} This is not a handoff.", parts[0])
}

/// The role an agent was given, else the one its work suggests. The API sends
/// a role nobody set as null.
fn agent_role(agent: &Value) -> &str {
    ["role", "inferred_role"]
        .into_iter()
        .find_map(|field| agent.get(field)?.as_str())
        .unwrap_or("general")
}

fn agent_display_label(agent: &Value) -> String {
    let pick = |key: &str| {
        agent
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let source = pick("title_source").unwrap_or("fallback");
    if let Some(title) = pick("title") {
        return title.to_string();
    }
    if let Some(inferred) = pick("inferred_title") {
        return if source == "inferred" {
            format!("{inferred} (inferred)")
        } else {
            inferred.to_string()
        };
    }
    if let Some(fb) = pick("fallback_label") {
        return fb.to_string();
    }
    mcp_client::agent_handle::fallback_label(
        pick("harness"),
        pick("device_name"),
        pick("repo_name"),
        pick("branch"),
        pick("session_id").or_else(|| pick("agent_id")),
    )
}

fn format_check_in(result: &Value, session_id: &str) -> String {
    let payload = result.get("data").unwrap_or(result);
    if let Some(agent) = payload.get("agent") {
        let label = agent_display_label(agent);
        let role = agent_role(agent);
        let status = agent
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("working");
        let agent_id = agent
            .get("agent_id")
            .and_then(Value::as_str)
            .unwrap_or(session_id);
        let device = agent
            .get("device_name")
            .and_then(Value::as_str)
            .map(|d| format!(" on {d}"))
            .unwrap_or_default();
        let pending = payload
            .get("pending_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        return format!(
            "Coordination check-in recorded: \"{label}\" (role={role}, status={status}, agent_id={agent_id}{device}). {pending} pending notice(s)."
        );
    }
    format!(
        "Coordination check-in recorded for session {session_id}. context() already heartbeats presence."
    )
}

fn format_agent_update(result: &Value) -> String {
    let payload = result.get("data").unwrap_or(result);
    let agent = payload.get("agent").unwrap_or(payload);
    let label = agent_display_label(agent);
    let role = agent_role(agent);
    let agent_id = agent
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("current");
    let vis = agent
        .get("team_visible")
        .and_then(Value::as_bool)
        .map(|b| format!(", team_visible={b}"))
        .unwrap_or_default();
    format!("Updated agent {agent_id}: \"{label}\" (role={role}{vis}).")
}

/// How many agents a list shows, a row each, when the call names no `limit`,
/// and the most it shows.
const AGENT_ROWS: usize = 40;
const AGENT_ROWS_MOST: usize = 200;

fn format_agents(result: &Value, limit: Option<i64>) -> String {
    let rows = limit
        .and_then(|limit| usize::try_from(limit).ok())
        .map_or(AGENT_ROWS, |limit| limit.clamp(1, AGENT_ROWS_MOST));
    let payload = result.get("data").unwrap_or(result);
    let agents = payload
        .get("agents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let team_enabled = payload
        .get("team_coordination_enabled")
        .and_then(Value::as_bool);
    let member_opt_in = payload.get("member_opt_in").and_then(Value::as_bool);

    let mut lines = Vec::new();
    let team_note = match (team_enabled, member_opt_in) {
        (Some(true), Some(true)) => {
            "Team Agent Coordination: enabled (opted in; metadata & coordination messages only — transcripts stay owner-only)."
        }
        (Some(true), Some(false)) => {
            "Team Agent Coordination: enabled for workspace, but you are not opted in (use coordination(action=\"settings\", member_opt_in=true) to join; transcripts stay owner-only)."
        }
        (Some(false), _) => {
            "Team Agent Coordination: disabled for this workspace (showing your own agents across devices only; enable via coordination(action=\"settings\", team_coordination_enabled=true))."
        }
        _ => "Showing discoverable agents across devices.",
    };
    let states: Vec<String> = VALID_AGENT_STATUSES
        .iter()
        .filter_map(|state| {
            let count = agents
                .iter()
                .filter(|agent| agent.get("status").and_then(Value::as_str) == Some(state))
                .count();
            (count > 0).then(|| format!("{count} {state}"))
        })
        .collect();
    lines.push(format!(
        "Coordination agents ({} found{}{}). {team_note}",
        agents.len(),
        if states.is_empty() { "" } else { ": " },
        states.join(", ")
    ));

    for agent in agents.iter().take(rows) {
        let label = agent_display_label(agent);
        let id = agent
            .get("agent_id")
            .or_else(|| agent.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let role = agent_role(agent);
        let status = agent
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("online");
        let is_self = agent
            .get("is_self")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let owner = if is_self {
            "you".to_string()
        } else {
            agent
                .get("owner_name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| "team member".to_string())
        };
        let device = agent
            .get("device_name")
            .and_then(Value::as_str)
            .unwrap_or("unknown-device");
        let harness = agent
            .get("harness")
            .and_then(Value::as_str)
            .unwrap_or("mcp");
        let repo_branch = match (
            agent.get("repo_name").and_then(Value::as_str),
            agent.get("branch").and_then(Value::as_str),
        ) {
            (Some(r), Some(b)) if !r.is_empty() && !b.is_empty() => format!(" {r}/{b}"),
            (Some(r), _) if !r.is_empty() => format!(" {r}"),
            _ => String::new(),
        };
        let activity = agent
            .get("current_activity")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|activity| format!(" — {}", cut_line(activity, 160)))
            .unwrap_or_default();
        // To the minute: whether an agent still answers is a matter of minutes.
        let seen = agent
            .get("last_heartbeat_at")
            .and_then(Value::as_str)
            .filter(|at| day(at).is_some())
            .and_then(|at| at.get(..16))
            .map(|minute| format!(", seen {}Z", display_title::one_line(minute)))
            .unwrap_or_default();
        lines.push(format!(
            "- [{status}] {} (id={id}, role={role}, owner={owner}, {harness}@{device}{repo_branch}{seen}){activity}",
            display_title::one_line(&label)
        ));
    }
    if agents.len() > rows {
        let raise = if rows < AGENT_ROWS_MOST {
            format!("limit={} lists them; ", agents.len().min(AGENT_ROWS_MOST))
        } else {
            String::new()
        };
        lines.push(format!(
            "… and {} more. {raise}status=, role= or device_id= narrows the list.",
            agents.len() - rows
        ));
    }
    lines.join("\n")
}

fn format_messages(result: &Value) -> String {
    let payload = result.get("data").unwrap_or(result);
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut lines = vec![format!(
        "Coordination messages: {} message(s).",
        messages.len()
    )];
    for msg in messages.iter().take(20) {
        let id = msg.get("id").and_then(Value::as_str).unwrap_or("?");
        let subject = msg
            .get("subject")
            .or_else(|| msg.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("(no subject)");
        let priority = msg
            .get("priority")
            .and_then(Value::as_str)
            .unwrap_or("normal");
        let sender = msg
            .pointer("/sender/agent_title")
            .or_else(|| msg.pointer("/sender/owner_name"))
            .and_then(Value::as_str)
            .unwrap_or("agent");
        let replies = msg.get("reply_count").and_then(Value::as_u64).unwrap_or(0);
        let delivery_states: Vec<String> = msg
            .get("deliveries")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .take(5)
                    .map(|d| {
                        let who = d
                            .get("recipient_label")
                            .and_then(Value::as_str)
                            .unwrap_or("agent");
                        let st = d.get("state").and_then(Value::as_str).unwrap_or("queued");
                        format!("{who}:{st}")
                    })
                    .collect()
            })
            .unwrap_or_default();
        let delivery_str = if delivery_states.is_empty() {
            String::new()
        } else {
            format!(" [{}]", delivery_states.join(", "))
        };
        let reply_str = if replies > 0 {
            format!(" ({replies} replies)")
        } else {
            String::new()
        };
        lines.push(format!(
            "- {id} ({priority}) from {sender}: {}{delivery_str}{reply_str}",
            one_line(subject, 120)
        ));
    }
    if let Some(next_after) = payload.get("next_after").and_then(json_cursor_string) {
        lines.push(format!("Cursor: after=\"{next_after}\""));
    }
    lines.join("\n")
}

fn format_route_preview(result: &Value) -> String {
    let payload = result.get("data").unwrap_or(result);
    let used_bison = payload
        .get("used_bison")
        .or_else(|| payload.pointer("/routing/used_bison"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let targets = payload
        .get("resolved_targets")
        .or_else(|| payload.pointer("/routing/resolved_targets"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let target_list: Vec<String> = targets
        .iter()
        .map(|t| {
            if let Some(name) = t.as_str() {
                return display_title::one_line(name);
            }
            let text = |key: &str| {
                t.get(key)
                    .and_then(Value::as_str)
                    .map(display_title::one_line)
                    .filter(|value| !value.is_empty())
            };
            match (text("label").or_else(|| text("title")), text("agent_id")) {
                (Some(name), Some(id)) => format!("{name} (id={id})"),
                (Some(name), None) => name,
                (None, Some(id)) => id,
                (None, None) => "agent".to_string(),
            }
        })
        .collect();
    let reason = payload
        .pointer("/routing/reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let priority = payload
        .pointer("/triage/priority")
        .and_then(Value::as_str)
        .unwrap_or("normal");
    let strategy = payload
        .pointer("/triage/delivery_strategy")
        .and_then(Value::as_str)
        .unwrap_or("next_turn");
    let mode_tag = if used_bison { "Bison" } else { "Deterministic" };
    format!(
        "Route preview ({mode_tag}): {} target(s) [{}], priority={priority}, delivery={strategy}{}.",
        target_list.len(),
        target_list.join(", "),
        if reason.is_empty() {
            String::new()
        } else {
            format!(" — {}", one_line(reason, 180))
        }
    )
}

/// One coordination item as `get` shows it: its title line, then what it
/// says. The title alone left an agent that asked for an item nothing to act
/// on, and agents went on to look its id up with memory's getters
/// (2026-11-24).
pub(crate) fn format_item(result: &Value, id: &str) -> String {
    let payload = result.get("data").unwrap_or(result);
    let text = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let title = text("title").unwrap_or(id);
    let kind = text("kind").unwrap_or("item");
    let title = display_title::one_line(title);
    let mut out = match text("status") {
        Some(status) => format!("Coordination item {id} ({kind}, {status}): {title}"),
        None => format!("Coordination item {id} ({kind}): {title}"),
    };
    let from: Vec<String> = [
        text("created_by").map(|from| format!("from {}", display_title::one_line(from))),
        text("created_at").map(display_title::one_line),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !from.is_empty() {
        out.push_str(&format!("\n{}", from.join(", ")));
    }
    if let Some(summary) = text("summary") {
        out.push_str("\n\n");
        out.push_str(&display_title::quoted_body(summary));
    }
    if let Some(why) = text("why_it_matters") {
        out.push_str("\n\nWhy it matters: ");
        out.push_str(&display_title::quoted_body(why));
    }
    let linked: Vec<String> = payload
        .get("linked_artifacts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|artifact| match artifact {
            Value::String(reference) => Some(display_title::one_line(reference)),
            Value::Object(fields) => {
                let kind = fields
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("artifact");
                let reference = ["id", "ref", "url"]
                    .into_iter()
                    .find_map(|key| fields.get(key)?.as_str())?;
                let title = fields
                    .get("title")
                    .and_then(Value::as_str)
                    .map(|title| format!(" ({})", display_title::one_line(title)))
                    .unwrap_or_default();
                Some(format!(
                    "{} {}{title}",
                    display_title::one_line(kind),
                    display_title::one_line(reference)
                ))
            }
            _ => None,
        })
        .collect();
    if !linked.is_empty() {
        out.push_str("\n\nLinked: ");
        out.push_str(&linked.join(", "));
    }
    out
}

/// What ack or dismiss does to a notice.
#[derive(Debug, Clone, Copy)]
enum NoticeVerb {
    Ack,
    Dismiss,
}

impl NoticeVerb {
    fn name(self) -> &'static str {
        match self {
            Self::Ack => "ack",
            Self::Dismiss => "dismiss",
        }
    }

    fn past(self) -> &'static str {
        match self {
            Self::Ack => "Acked",
            Self::Dismiss => "Dismissed",
        }
    }
}

/// The longest reply the API takes (`ReplyNoticeRequest`).
const REPLY_MAX_CHARS: usize = 2000;

/// The API's 404 for a notice action: the notice is not this session's. A
/// notice belongs to the session it was delivered to; after a session moves,
/// the same item reaches it as a new notice. ack said so; reply and dismiss
/// passed on the bare 404 (2026-11-03).
fn not_this_sessions_notice(notice_id: &str, error: Error) -> Error {
    match error {
        Error::Http { status: 404, .. } => Error::refused(
            mcp_types::ValidationReason::ReferenceNotFound,
            format!(
                "`notice_id` {notice_id} is not one of this session's notices. Sending this call again will get this same answer. A notice belongs to the session it was delivered to; after a session moves, the same item comes back as a new notice: coordination(action=\"inbox\") lists this session's notices with their ids."
            ),
        ),
        other => other,
    }
}

fn format_reply(result: &Value, notice_id: &str) -> String {
    let payload = result.get("data").unwrap_or(result);
    let created = payload
        .get("created")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let to_session = payload
        .pointer("/notice/to_session_id")
        .and_then(Value::as_str)
        .unwrap_or("the origin session");
    if created {
        format!(
            "Replied to coordination notice {notice_id}; {to_session} sees it on its next turn. The original notice is now marked replied."
        )
    } else {
        format!("An identical reply to coordination notice {notice_id} already exists; nothing new was sent.")
    }
}

/// One notice as `get` shows it: its line with the call that acknowledges it,
/// who sent it and when, and its body on its own lines. The one-line reason
/// of a long message ends after 1,200 characters, so a body is shown for
/// itself.
pub(crate) fn format_notice(result: &Value, id: &str) -> String {
    let payload = result.get("data").unwrap_or(result);
    let text = |field: &str| notice_field(payload, field);
    // A body that is the reason itself says nothing of its own.
    let body = text("body").filter(|body| Some(*body) != text("reason"));
    let subject = text("subject").filter(|_| body.is_some());
    let mut out = crate::notices::coordination_notice_line(
        subject.or(text("reason")).unwrap_or("shared context"),
        id,
        false,
        text("urgency"),
    );
    let mut from: Vec<String> = notice_sender(payload)
        .map(|name| format!("from {}", display_title::one_line(name)))
        .into_iter()
        .collect();
    if let Some(session) = payload
        .get("from_session_id")
        .or_else(|| payload.pointer("/sender/session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|session| !session.is_empty())
    {
        from.push(format!("session {}", display_title::one_line(session)));
    }
    if let Some(at) = text("created_at") {
        from.push(display_title::one_line(at));
    }
    if !from.is_empty() {
        out.push_str(&format!("\n{}", from.join(", ")));
    }
    if let Some(body) = body {
        out.push_str("\n\n");
        out.push_str(&display_title::quoted_body(body));
        if let Some(why) = text("why_it_matters") {
            out.push_str("\n\nWhy it matters: ");
            out.push_str(&display_title::quoted_body(why));
        }
        out.push('\n');
    }
    if let Some(item) = text("item_id") {
        out.push_str(&format!(
            "\nThe item it is about: coordination(action=\"get\", id=\"{}\")",
            display_title::one_line(item)
        ));
    }
    out
}

fn format_settings(result: &Value) -> String {
    let root = result.get("data").unwrap_or(result);
    let ws_payload = root
        .get("settings")
        .map(|s| s.get("data").unwrap_or(s))
        .unwrap_or(root);
    let pref_root = root
        .get("preferences")
        .map(|p| p.get("data").unwrap_or(p))
        .unwrap_or(root);
    let enabled = ws_payload.get("enabled").and_then(Value::as_bool);
    let workspace_enabled = ws_payload.get("workspace_enabled").and_then(Value::as_bool);
    let project_enabled = ws_payload.get("project_enabled").and_then(Value::as_bool);
    let team_enabled = ws_payload
        .get("team_coordination_enabled")
        .and_then(Value::as_bool);
    let member_opt_in = pref_root
        .get("member_opt_in")
        .or_else(|| pref_root.get("opted_in"))
        .or_else(|| pref_root.pointer("/member_preference/opted_in"))
        .or_else(|| ws_payload.pointer("/member_preference/opted_in"))
        .and_then(Value::as_bool);
    let visibility = pref_root
        .get("visibility_level")
        .or_else(|| pref_root.pointer("/member_preference/visibility_level"))
        .or_else(|| ws_payload.pointer("/member_preference/visibility_level"))
        .and_then(Value::as_str);

    // Keep legacy concise shape when only v2 flags are returned.
    if team_enabled.is_none() && member_opt_in.is_none() && visibility.is_none() {
        return match (enabled, workspace_enabled, project_enabled) {
            (Some(enabled), Some(workspace_enabled), Some(project_enabled)) => format!(
                "Coordination settings: enabled={enabled} workspace_enabled={workspace_enabled} project_enabled={project_enabled}"
            ),
            (Some(enabled), _, _) => format!("Coordination settings: enabled={enabled}"),
            _ => "Coordination settings".to_string(),
        };
    }

    let shown = |value: &Value| match value {
        Value::Bool(on) => Some(on.to_string()),
        Value::String(text) => Some(display_title::one_line(text)),
        _ => None,
    };
    let workspace: Vec<String> = [
        "enabled",
        "workspace_enabled",
        "project_enabled",
        "team_coordination_enabled",
        "team_scope",
        "allow_cross_member_discovery",
        "allow_cross_member_messaging",
        "allow_cross_member_role_routing",
        "allow_cross_member_broadcast",
        "broadcast_permission",
        "bison_routing_enabled",
        "bison_cross_member_routing",
        "default_member_opt_in",
    ]
    .into_iter()
    .filter_map(|key| Some(format!("{key}={}", shown(ws_payload.get(key)?)?)))
    .collect();
    let mut own: Vec<String> = Vec::new();
    if let Some(opt) = member_opt_in {
        own.push(format!("member_opt_in={opt}"));
    }
    if let Some(vis) = visibility {
        own.push(format!("visibility_level={}", display_title::one_line(vis)));
    }
    let preference = |key: &str| {
        pref_root
            .get(key)
            .or_else(|| pref_root.get("member_preference")?.get(key))
            .or_else(|| ws_payload.get("member_preference")?.get(key))
    };
    own.extend(
        [
            "receive_from",
            "default_agent_team_visible",
            "expose_device_name",
            "expose_activity_summary",
        ]
        .into_iter()
        .filter_map(|key| Some(format!("{key}={}", shown(preference(key)?)?))),
    );
    own.push("share_transcripts=false (owner-only transcript bodies stay private)".to_string());
    let mut out = format!("Coordination settings: {}", workspace.join(", "));
    if let Some(may) = ws_payload
        .get("can_manage_workspace_settings")
        .and_then(Value::as_bool)
    {
        out.push_str(if may {
            " (you may change them)"
        } else {
            " (an owner or admin changes them)"
        });
    }
    out.push_str(&format!("\nYour own: {}", own.join(", ")));
    out
}

pub fn register_coordination_tools(
    registry: &mut crate::registry::ToolRegistry,
    client: ContextStreamClient,
    session: Arc<mcp_session::SessionManager>,
) {
    registry.register(
        "coordination",
        Arc::new(CoordinationTool::new(client).with_session(session)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inbox_notices_read_unwrapped_client_payload() {
        let inbox = json!({
            "notices": [{"id": "n1", "reason": "API contract changed"}],
            "items": [{"id": "i1"}]
        });
        let notices = inbox_notices(&inbox);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["id"], "n1");
        let text = format_inbox(&inbox, false);
        assert!(text.contains("[COORDINATION] API contract changed"));
        assert!(text.contains("notice_id=\"n1\""));
    }

    #[test]
    fn inbox_notices_read_wrapped_api_payload() {
        let inbox = json!({
            "data": {
                "notices": [{"id": "n2", "reason": "Shared decision"}],
                "items": []
            }
        });
        assert_eq!(inbox_notices(&inbox).len(), 1);
        assert!(format_inbox(&inbox, false).contains("notice_id=\"n2\""));
    }

    #[test]
    fn other_project_notices_are_prefixed_and_never_auto_acked() {
        let current = Uuid::new_v4();
        let other = Uuid::new_v4();
        let inbox = json!({
            "notices": [
                {"id": "n1", "reason": "Shared decision", "from_project_id": current.to_string()},
                {"id": "n2", "reason": "Schema freeze", "from_project_id": other.to_string(), "urgency": "high"},
                {"id": "n3", "reason": "No project on notice"}
            ]
        });
        let text = format_coordination_notices(&inbox, Some(current), 5);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            "[COORDINATION] Shared decision — ack via coordination(action=\"ack\", notice_id=\"n1\")"
        );
        assert!(lines[1].starts_with("[COORDINATION] [other project] Schema freeze (urgency=high)"));
        assert!(!lines[2].contains("[other project]"));
        // Only the manual ack call is described; no line claims an ack happened.
        assert!(!text.to_ascii_lowercase().contains("acked"));
    }

    // An agent that has asked its person something goes on only when it knows
    // that the answer is theirs: their other agents write to it as well.
    #[test]
    fn a_notice_that_a_person_typed_says_who_it_was() {
        let mut notice = json!({
            "id": "n1", "reason": "Dollars, please", "direct": true, "urgency": "info", "to_user_id": "u-1",
            "sender": {"user_id": "u-1", "owner_name": "Olive Reed", "agent_title": null},
            "metadata": {"by_person": true, "source": "message_v3"}
        });
        let line =
            |notice: &Value| format_coordination_notices(&json!({"notices": [notice]}), None, 5);
        assert!(line(&notice).starts_with(
            "[COORDINATION] Your user wrote to you on the Agent Hub, signed in to ContextStream: Dollars, please (urgency=info) — ack via"
        ));
        notice["sender"]["user_id"] = json!("u-2");
        assert!(line(&notice).starts_with(
            "[COORDINATION] Olive Reed, a teammate of your user, wrote to you on the Agent Hub, signed in"
        ));
        for (typed, source) in [(false, "message_v3"), (true, "agent_feedback")] {
            notice["metadata"] = json!({"by_person": typed, "source": source});
            assert!(!line(&notice).contains("wrote to you"));
        }
    }

    #[test]
    fn truncation_trailer_counts_remaining_notices() {
        let notices: Vec<Value> = (0..7)
            .map(|index| json!({"id": format!("n{index}"), "reason": format!("reason {index}")}))
            .collect();
        let inbox = json!({"notices": notices, "truncated": true, "total_pending": 12});
        let text = format_coordination_notices(&inbox, None, 5);
        assert_eq!(text.matches("[COORDINATION]").count(), 6);
        assert!(text.contains("[COORDINATION] … 7 more"));

        let inbox = json!({"notices": [{"id": "a", "reason": "r"}], "truncated": true});
        let text = format_coordination_notices(&inbox, None, 5);
        assert!(text.contains("… 1 more"));

        let inbox = json!({"notices": [{"id": "a", "reason": "r"}]});
        assert!(!format_coordination_notices(&inbox, None, 5).contains("more"));
        assert!(format_coordination_notices(&json!({"notices": []}), None, 5).is_empty());
    }

    #[test]
    fn share_kind_is_validated_client_side() {
        assert_eq!(validate_kind(None).unwrap(), "knowledge");
        assert_eq!(validate_kind(Some("Decision")).unwrap(), "decision");
        assert_eq!(validate_kind(Some(" STATUS ")).unwrap(), "status");
        for kind in VALID_KINDS {
            assert_eq!(validate_kind(Some(kind)).unwrap(), *kind);
        }
        // The API enum (handlers/coordination.rs coordination_kind_is_known).
        assert_eq!(
            VALID_KINDS,
            &[
                "decision",
                "constraint",
                "api_contract",
                "risk",
                "status",
                "knowledge"
            ]
        );
        for legacy in [
            "note", "warning", "insight", "blocker", "request", "handoff",
        ] {
            let err = validate_kind(Some(legacy)).unwrap_err().to_string();
            assert!(err.contains("Invalid coordination kind"), "{legacy}");
            assert!(err.contains("knowledge"), "{legacy}");
        }
    }

    #[test]
    fn reply_text_names_the_origin_session_and_dedup_outcome() {
        let created = json!({"data": {"created": true, "notice": {"to_session_id": "origin-1"}, "reply_to": "n1"}});
        let text = format_reply(&created, "n1");
        assert!(text.contains("Replied to coordination notice n1"));
        assert!(text.contains("origin-1 sees it on its next turn"));
        assert!(text.contains("marked replied"), "{text}");
        assert!(!text.contains("still open"), "{text}");
        let duplicate = json!({"created": false, "notice": {"to_session_id": "origin-1"}});
        assert!(format_reply(&duplicate, "n1").contains("already exists"));
        assert!(VALID_ACTIONS.contains(&"reply"));
    }

    #[test]
    fn share_and_settings_text_include_ids_and_flags() {
        let share = json!({"id": "item-1", "title": "Ranking"});
        assert!(format_share(&share, "Ranking").contains("item-1"));
        // #310: a share that names an agent says whether it reached anyone.
        let none_live = serde_json::json!({"data": {"id": "item-2", "delivery": {"to": "no-such-agent", "live_sessions": 0}}});
        assert!(format_share(&none_live, "probe").contains("No live agent named \"no-such-agent\""));
        let live = serde_json::json!({"data": {"id": "item-3", "delivery": {"to": "qa-b", "live_sessions": 1}}});
        assert!(format_share(&live, "probe").contains("Delivered to 1 live session(s) of qa-b"));
        let settings = json!({
            "enabled": true,
            "workspace_enabled": true,
            "project_enabled": false
        });
        assert_eq!(
            format_settings(&settings),
            "Coordination settings: enabled=true workspace_enabled=true project_enabled=false"
        );
    }

    #[tokio::test]
    async fn share_validates_missing_scope_without_leaking_backend_origin_field_names() {
        let config = mcp_types::Config {
            api_url: "http://127.0.0.1:9".to_string(),
            ..Default::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(mcp_session::SessionManager::new(client.clone(), config));
        let tool = CoordinationTool::new(client).with_session(session.clone());
        let ws = Uuid::new_v4();

        // Missing workspace_id and project_id: fails fast naming workspace_id.
        let err = tool
            .execute(json!({
                "action": "share",
                "kind": "status",
                "title": "qa test",
                "summary": "test"
            }))
            .await
            .expect_err("missing workspace_id should fail client-side");
        let msg = err.to_string();
        assert!(
            msg.contains("workspace_id is required for action=\"share\""),
            "{msg}"
        );
        assert!(!msg.contains("origin_workspace_id"), "{msg}");

        // Explicit workspace_id without project_id and no session scope: fails fast naming project_id.
        let err = tool
            .execute(json!({
                "action": "share",
                "workspace_id": ws.to_string(),
                "kind": "status",
                "title": "qa test",
                "summary": "test"
            }))
            .await
            .expect_err("missing project_id should fail client-side");
        let msg = err.to_string();
        assert!(
            msg.contains("project_id is required for action=\"share\""),
            "{msg}"
        );
        assert!(!msg.contains("origin_project_id"), "{msg}");
        // It says why: this session has no project. "Call init first" misled
        // agents whose init was in another session (2026-11-02).
        assert!(msg.contains("this session has no project"), "{msg}");
        assert!(!msg.contains("call init(...) first"), "{msg}");

        // Session scope in Workspace A is not borrowed when caller names Workspace B without project_id.
        let other_ws = Uuid::new_v4();
        let session_proj = Uuid::new_v4();
        session
            .update_scope(Some(ws), Some(session_proj), None)
            .await;
        let err = tool
            .execute(json!({
                "action": "share",
                "workspace_id": other_ws.to_string(),
                "kind": "status",
                "title": "qa test",
                "summary": "test"
            }))
            .await
            .expect_err("cross-workspace share without project_id should fail client-side");
        let msg = err.to_string();
        assert!(
            msg.contains("project_id is required for action=\"share\""),
            "{msg}"
        );
        // And here why the session's project isn't used.
        assert!(msg.contains("is not this session's"), "{msg}");
    }

    /// The API takes `task_summary` for what the person asked, which only
    /// they may read, and `current_activity` for what the agent does. An agent
    /// that gives one line gives the second.
    #[tokio::test]
    async fn a_check_in_of_the_agents_own_words_says_what_it_does() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            let mut bodies = Vec::new();
            while bodies.len() < 3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 16 * 1024];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]).to_string();
                let (_, body) = request.split_once("\r\n\r\n").expect("a body");
                bodies.push(serde_json::from_str::<Value>(body).expect("JSON"));
                let answer = r#"{"data":{"agent_id":"11111111-1111-4111-8111-111111111111"}}"#;
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
            bodies
        });
        let config = mcp_types::Config {
            api_url: format!("http://{addr}/api/v1"),
            api_key: Some("test-key".to_string()),
            ..Default::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(mcp_session::SessionManager::new(client.clone(), config));
        session
            .update_scope(Some(Uuid::new_v4()), Some(Uuid::new_v4()), None)
            .await;
        let tool = CoordinationTool::new(client).with_session(session);
        for given in [
            json!({"task_summary": "Renaming the cart"}),
            json!({"current_activity": "Renaming the cart", "task_summary": "Renaming the cart"}),
            json!({"current_activity": "Running the tests", "task_summary": "The cart gets a new name"}),
        ] {
            let mut call = json!({"action": "check_in", "session_id": "s"});
            for (key, value) in given.as_object().unwrap() {
                call[key] = value.clone();
            }
            tool.execute(call).await.expect("checked in");
        }
        let bodies = served.await.unwrap();
        for body in &bodies[..2] {
            assert_eq!(body["current_activity"], "Renaming the cart", "{body}");
            assert!(body.get("task_summary").is_none(), "{body}");
        }
        assert_eq!(bodies[2]["current_activity"], "Running the tests");
        assert_eq!(bodies[2]["task_summary"], "The cart gets a new name");
    }

    /// An agent writes its client's id from memory, or takes its parent's from
    /// what it was told; its client knows. For somebody else it speaks itself.
    #[tokio::test]
    async fn an_agent_that_checks_itself_in_is_the_session_its_client_names() {
        use mcp_client::host_session::{run_with, HostSession};
        let named = |id: &str, parent: Option<&str>| {
            Some(HostSession {
                id: id.to_string(),
                parent: parent.map(str::to_string),
            })
        };
        let root = || named("root", None);
        let subagent = || named("sub", Some("root"));
        let cases = [
            // Its client says nothing: as the agent wrote it.
            (None, json!({}), (None, None)),
            (
                None,
                json!({"host_session_id": "said", "parent_session_id": "p"}),
                (Some("said"), Some("p")),
            ),
            // It checks itself in, whatever it calls itself.
            (root(), json!({}), (Some("root"), None)),
            (
                root(),
                json!({"session_id": "cs-1", "host_session_id": "said"}),
                (Some("root"), None),
            ),
            (
                root(),
                json!({"session_id": "root", "host_session_id": "said"}),
                (Some("root"), None),
            ),
            (
                subagent(),
                json!({"host_session_id": "root", "parent_session_id": "cs-0"}),
                (Some("sub"), Some("root")),
            ),
            (
                subagent(),
                json!({"session_id": "cs-0"}),
                (Some("sub"), Some("root")),
            ),
            // It checks in a worker of its own, or says who started it.
            (root(), json!({"session_id": "worker-1"}), (None, None)),
            (
                root(),
                json!({"session_id": "worker-1", "parent_session_id": "cs-1"}),
                (None, Some("cs-1")),
            ),
            (
                root(),
                json!({"parent_session_id": "the-one-that-started-it"}),
                (None, Some("the-one-that-started-it")),
            ),
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = mcp_types::Config {
            api_url: format!("http://{}/api/v1", listener.local_addr().unwrap()),
            api_key: Some("test-key".to_string()),
            ..Default::default()
        };
        let expected = cases.len();
        let served = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut bodies = Vec::new();
            while bodies.len() < expected {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 16 * 1024];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]).to_string();
                let (_, body) = request.split_once("\r\n\r\n").expect("a body");
                bodies.push(serde_json::from_str::<Value>(body).expect("JSON"));
                let answer = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":{}}";
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
            bodies
        });
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(mcp_session::SessionManager::new(client.clone(), config));
        session
            .initialize_named_or_given(
                Some(Uuid::new_v4()),
                Some(Uuid::new_v4()),
                None,
                None,
                Some("cs-1".to_string()),
                None,
            )
            .await;
        let tool = CoordinationTool::new(client).with_session(session);
        let mut wanted = Vec::new();
        for (host, given, ids) in cases {
            let mut call = json!({"action": "check_in"});
            for (key, value) in given.as_object().unwrap() {
                call[key] = value.clone();
            }
            wanted.push((call.clone(), ids));
            run_with(host, tool.execute(call))
                .await
                .expect("checked in");
        }
        for (body, (call, ids)) in served.await.unwrap().iter().zip(wanted) {
            let said = |field: &str| body.get(field).and_then(Value::as_str);
            assert_eq!(
                (said("host_session_id"), said("parent_session_id")),
                ids,
                "{call}"
            );
        }
    }

    #[tokio::test]
    async fn share_inherits_active_session_scope_when_omitted() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(tokio::sync::Mutex::new(None::<Value>));
        let captured_srv = captured.clone();

        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            if let Some((_, body)) = req.split_once("\r\n\r\n") {
                if let Ok(parsed) = serde_json::from_str::<Value>(body) {
                    *captured_srv.lock().await = Some(parsed);
                }
            }
            let resp_body =
                r#"{"data":{"id":"11111111-1111-4111-8111-111111111111","title":"qa test"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let config = mcp_types::Config {
            api_url: format!("http://{addr}/api/v1"),
            api_key: Some("test-key".to_string()),
            ..Default::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(mcp_session::SessionManager::new(client.clone(), config));
        let ws = Uuid::new_v4();
        let proj = Uuid::new_v4();
        session.update_scope(Some(ws), Some(proj), None).await;

        let tool = CoordinationTool::new(client).with_session(session);
        let res = tool
            .execute(json!({
                "action": "share",
                "kind": "status",
                "title": "qa test",
                "summary": "test"
            }))
            .await
            .expect("share should inherit session scope");
        assert!(!res.is_error);
        srv.await.unwrap();

        let body = captured.lock().await.clone().expect("captured body");
        assert_eq!(body["workspace_id"], ws.to_string());
        assert_eq!(body["project_id"], proj.to_string());
        assert!(body.get("to").is_none());
    }

    #[tokio::test]
    async fn share_to_names_the_recipient_and_the_sending_session() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(tokio::sync::Mutex::new(None::<Value>));
        let captured_srv = captured.clone();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            if let Some((_, body)) = req.split_once("\r\n\r\n") {
                if let Ok(parsed) = serde_json::from_str::<Value>(body) {
                    *captured_srv.lock().await = Some(parsed);
                }
            }
            let resp_body = r#"{"data":{"id":"11111111-1111-4111-8111-111111111111"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let config = mcp_types::Config {
            api_url: format!("http://{addr}/api/v1"),
            api_key: Some("test-key".to_string()),
            ..Default::default()
        };
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(mcp_session::SessionManager::new(client.clone(), config));
        session
            .update_scope(Some(Uuid::new_v4()), Some(Uuid::new_v4()), None)
            .await;
        session
            .set_api_session_id(Some("sender-session".into()))
            .await;

        let tool = CoordinationTool::new(client).with_session(session);
        let res = tool
            .execute(json!({
                "action": "share",
                "kind": "status",
                "title": "Kimi key funded",
                "to": " cc-qa ",
            }))
            .await
            .expect("share with to");
        assert!(!res.is_error);
        srv.await.unwrap();

        let body = captured.lock().await.clone().expect("captured body");
        assert_eq!(body["to"], "cc-qa");
        assert_eq!(body["session_id"], "sender-session");
    }
}

/// `text` on one line, cut to `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod coordination_item_line_tests {
    use super::*;

    #[test]
    fn inbox_items_are_listed_not_only_counted() {
        let result = serde_json::json!({"items": [
            {"id": "247b1040", "kind": "decision", "title": "To mcp-eng: #365 is yours",
             "summary": "The first tool call re-stamps associated_at.", "created_by": "coordinator"},
        ], "notices": []});
        let text = format_inbox(&result, false);
        assert!(
            text.contains("Coordination inbox: 0 notice(s), 1 item(s)."),
            "{text}"
        );
        assert!(
            text.contains("- 247b1040 [decision] To mcp-eng: #365 is yours — The first tool call re-stamps associated_at. (from coordinator)"),
            "{text}"
        );
    }
}

#[cfg(test)]
mod short_id_tests {
    use super::*;
    use crate::testing::{MockConnections, ServedRequests, TestFixtures};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ITEM: &str = "550e8400-e29b-41d4-a716-446655440000";
    const NOTICE: &str = "660e8400-e29b-41d4-a716-446655440000";

    /// Answers the inbox with one item and one notice, and an item read with
    /// the item; returns the request lines it saw.
    fn serve(listener: tokio::net::TcpListener) -> ServedRequests<Vec<String>> {
        let (mut connections, done) = MockConnections::new(listener);
        let task = tokio::spawn(async move {
            let mut lines = Vec::new();
            while let Some(mut socket) = connections.accept().await {
                let mut buffer = vec![0u8; 16 * 1024];
                let read = socket.read(&mut buffer).await.expect("read request");
                let request = String::from_utf8_lossy(&buffer[..read]);
                let line = request.lines().next().unwrap_or_default().to_string();
                let body = if line.contains("/coordination/inbox") {
                    serde_json::json!({"items": [{"id": ITEM, "title": "Coordinator: go"}],
                                       "notices": [{"id": NOTICE, "item_id": ITEM}]})
                } else if line.contains(&format!("/coordinations/{ITEM}")) {
                    serde_json::json!({"id": ITEM, "title": "Coordinator: go", "summary": "Go."})
                } else {
                    serde_json::json!({})
                }
                .to_string();
                lines.push(line);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
            lines
        });
        ServedRequests::new(task, done)
    }

    async fn tool() -> (CoordinationTool, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{}", listener.local_addr().expect("addr"));
        config.api_key = Some("test-key".to_string());
        (
            CoordinationTool::new(ContextStreamClient::new(config)),
            listener,
        )
    }

    #[tokio::test]
    async fn an_item_is_read_by_the_start_of_its_id() {
        // Reports quote items by 8 characters ("item=550e8400"); get answered
        // "Invalid coordination id" (10 times in a day, 2026-11-01).
        let (tool, listener) = tool().await;
        let seen = serve(listener);
        let result = tool
            .execute(serde_json::json!({"action": "get", "id": "550e8400",
                                        "workspace_id": TestFixtures::workspace_id()}))
            .await
            .expect("the item is read");
        assert!(!result.is_error, "{result:?}");
        let lines = seen.await.unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("/coordinations/{ITEM}"))),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn an_id_that_starts_nothing_says_how_to_pass_it() {
        let (tool, listener) = tool().await;
        let _seen = serve(listener);
        let err = tool
            .execute(serde_json::json!({"action": "ack", "notice_id": "abcdef12",
                                        "workspace_id": TestFixtures::workspace_id()}))
            .await
            .expect_err("no notice starts with abcdef12");
        let text = err.to_string();
        // An agent tried one id as a coordination item five times and then as
        // a memory event ten times: say the same call gets the same answer,
        // and which tools open the other kinds of record an id may be.
        for part in [
            "No coordination items or notices found matching `notice_id` \"abcdef12\"",
            "Sending this call again will get this same answer.",
            "Pass the whole 36-character id, as coordination(action=\"inbox\") shows it.",
            "entity(kind=\"ticket\", action=\"get\", id=...) for a ticket",
            "memory(action=\"get_event\", event_id=...) for a memory event",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("coordination(action=\"get\""), "{text}");
        assert_eq!(
            crate::registry::refused_argument(&tool.input_schema(), &text).as_deref(),
            Some("notice_id")
        );
        let err = tool
            .execute(
                serde_json::json!({"action": "ack", "notice_id": "not-an-id",
                                        "workspace_id": TestFixtures::workspace_id()}),
            )
            .await
            .expect_err("not an id");
        assert!(
            err.to_string()
                .contains("coordination(action=\"inbox\") lists them"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn the_start_of_several_ids_is_answered_with_them_and_nothing_is_done() {
        const TWIN_A: Uuid = Uuid::from_u128(0x770e8400_e29b_41d4_a716_446655440001);
        const TWIN_B: Uuid = Uuid::from_u128(0x770e8400_e29b_41d4_a716_446655440002);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{}", listener.local_addr().expect("addr"));
        config.api_key = Some("test-key".to_string());
        let tool = CoordinationTool::new(ContextStreamClient::new(config));
        let (mut connections, done) = MockConnections::new(listener);
        let seen = tokio::spawn(async move {
            let mut lines = Vec::new();
            while let Some(mut socket) = connections.accept().await {
                let mut buffer = vec![0u8; 16 * 1024];
                let read = socket.read(&mut buffer).await.expect("read request");
                let request = String::from_utf8_lossy(&buffer[..read]);
                lines.push(request.lines().next().unwrap_or_default().to_string());
                let body = serde_json::json!({
                    "items": [{"id": TWIN_A, "title": "Deploy the API"}],
                    "notices": [{"id": TWIN_B, "item_id": TWIN_A, "reason": "Deploy request"}]
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
            lines
        });
        let seen = ServedRequests::new(seen, done);
        for action in ["get", "ack", "dismiss"] {
            let param = if action == "get" { "id" } else { "notice_id" };
            let result = tool
                .execute(serde_json::json!({"action": action, param: "770e8400",
                                            "workspace_id": TestFixtures::workspace_id()}))
                .await
                .expect("a candidate answer");
            assert!(result.is_error, "{action}: nothing was done");
            let text = match &result.content[0] {
                mcp_types::tool::ContentItem::Text { text } => text.clone(),
                other => panic!("text expected, got {other:?}"),
            };
            assert!(
                text.starts_with(
                    "[CANDIDATES] 2 coordination items or notices have an id starting with \"770e8400\""
                ),
                "{action}: {text}"
            );
            assert!(
                text.contains(&TWIN_A.to_string()) && text.contains(&TWIN_B.to_string()),
                "{text}"
            );
            assert!(
                text.ends_with(&format!(
                    "Retry: coordination(action=\"{action}\", {param}=\"<id>\")"
                )),
                "{text}"
            );
        }
        let lines = seen.await.unwrap();
        assert!(
            lines
                .iter()
                .all(|line| line.contains("/coordination/inbox")),
            "only the inbox was read: {lines:?}"
        );
    }

    #[tokio::test]
    async fn a_share_names_the_callers_session_so_replies_reach_it() {
        // 0 of 708 agents' shares named a sending session (2026-11-01): on the
        // stateless gateway there is no session state, so every reply to them
        // was refused with "no origin session".
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{}", listener.local_addr().expect("addr"));
        config.api_key = Some("test-key".to_string());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buffer = vec![0u8; 16 * 1024];
            let read = socket.read(&mut buffer).await.expect("read");
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let body = r#"{"id": "550e8400-e29b-41d4-a716-446655440000", "title": "t"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.expect("write");
            request
        });
        let tool = CoordinationTool::new(ContextStreamClient::new(config));
        tool.execute(
            serde_json::json!({"action": "share", "title": "t", "summary": "s",
                                        "workspace_id": TestFixtures::workspace_id(),
                                        "project_id": TestFixtures::project_id(),
                                        "session_id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"}),
        )
        .await
        .expect("shared");
        let request = server.await.unwrap();
        assert!(
            request.contains(r#""session_id":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee""#),
            "{request}"
        );
    }

    #[test]
    fn inbox_limit_sent_as_a_string_is_read_as_a_number() {
        // `limit: "6"` failed the schema ("invalid type: string \"6\", expected
        // i64"): limit wasn't declared, so it wasn't coerced like other integers.
        let tool = CoordinationTool::new(ContextStreamClient::new(TestFixtures::test_config()));
        let mut input = serde_json::json!({"action": "inbox", "limit": "6"});
        crate::input_shape::normalize_arguments(&tool.input_schema(), &mut input);
        assert_eq!(input["limit"], serde_json::json!(6));
        let parsed: CoordinationInput = serde_json::from_value(input).expect("parses");
        assert_eq!(parsed.limit, Some(6));
    }
}

#[cfg(test)]
mod notice_refusal_tests {
    //! Agents' coordination calls that the API refused (telemetry,
    //! 2026-11-03): replies and acks to notices that are not this session's
    //! (404), replies to notices whose share named no sending session, and a
    //! reply longer than the API takes (400). Each refusal names the argument
    //! it is about, so an agent knows what to change and the gateway's
    //! telemetry records it.
    use super::*;
    use crate::testing::{MockConnections, ServedRequests, TestFixtures};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const NOTICE: &str = "660e8400-e29b-41d4-a716-446655440000";

    /// Answers every request with `status` and `body`; returns the request
    /// lines it saw.
    fn answer_all(
        listener: tokio::net::TcpListener,
        status: u16,
        body: &'static str,
    ) -> ServedRequests<Vec<String>> {
        let (mut connections, done) = MockConnections::new(listener);
        let task = tokio::spawn(async move {
            let mut lines = Vec::new();
            while let Some(mut socket) = connections.accept().await {
                let mut buffer = vec![0u8; 16 * 1024];
                let read = socket.read(&mut buffer).await.expect("read request");
                let request = String::from_utf8_lossy(&buffer[..read]);
                lines.push(request.lines().next().unwrap_or_default().to_string());
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
            lines
        });
        ServedRequests::new(task, done)
    }

    async fn tool() -> (CoordinationTool, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{}", listener.local_addr().expect("addr"));
        config.api_key = Some("test-key".to_string());
        (
            CoordinationTool::new(ContextStreamClient::new(config)),
            listener,
        )
    }

    fn named(tool: &CoordinationTool, error: &Error) -> Option<String> {
        crate::registry::refused_argument(&tool.input_schema(), &error.to_string())
    }

    #[tokio::test]
    async fn a_notice_that_is_not_this_sessions_is_said_so_for_ack_reply_and_dismiss() {
        for input in [
            serde_json::json!({"action": "ack"}),
            serde_json::json!({"action": "reply", "message": "Thanks."}),
            serde_json::json!({"action": "dismiss"}),
        ] {
            let (tool, listener) = tool().await;
            let _seen = answer_all(
                listener,
                404,
                r#"{"error":{"code":"not_found","message":"Coordination notice not found"}}"#,
            );
            let mut input = input;
            input["notice_id"] = serde_json::json!(NOTICE);
            input["workspace_id"] = serde_json::json!(TestFixtures::workspace_id());
            let error = tool.execute(input.clone()).await.expect_err("refused");
            assert!(
                matches!(
                    error,
                    Error::Refused {
                        reason: mcp_types::ValidationReason::ReferenceNotFound,
                        ..
                    }
                ),
                "{input}: {error}"
            );
            let text = error.to_string();
            assert!(
                text.contains("is not one of this session's notices"),
                "{input}: {text}"
            );
            assert!(
                text.contains("Sending this call again will get this same answer."),
                "{input}: {text}"
            );
            assert!(
                text.contains("coordination(action=\"inbox\")"),
                "{input}: {text}"
            );
            assert_eq!(
                named(&tool, &error).as_deref(),
                Some("notice_id"),
                "{input}: {text}"
            );
        }
    }

    #[tokio::test]
    async fn a_notice_with_no_sending_session_names_the_notice_not_the_action() {
        let (tool, listener) = tool().await;
        let _seen = answer_all(
            listener,
            400,
            r#"{"error":{"code":"bad_request","message":"This notice has no origin session to reply to; ack or dismiss it instead"}}"#,
        );
        let error = tool
            .execute(
                serde_json::json!({"action": "reply", "notice_id": NOTICE, "message": "Thanks.",
                                        "workspace_id": TestFixtures::workspace_id()}),
            )
            .await
            .expect_err("refused");
        let text = error.to_string();
        assert!(text.contains("can't take a reply"), "{text}");
        // It used to be counted as a bad `action`, the first declared word in it.
        assert_eq!(named(&tool, &error).as_deref(), Some("notice_id"), "{text}");
    }

    #[tokio::test]
    async fn a_reply_longer_than_the_api_takes_is_refused_before_it_is_sent() {
        let (tool, listener) = tool().await;
        let seen = answer_all(listener, 200, "{}");
        let error = tool
            .execute(serde_json::json!({"action": "reply", "notice_id": NOTICE,
                                        "message": "x".repeat(2001),
                                        "workspace_id": TestFixtures::workspace_id()}))
            .await
            .expect_err("too long");
        let text = error.to_string();
        assert!(text.contains("2000"), "{text}");
        assert!(text.contains("2001"), "{text}");
        assert_eq!(named(&tool, &error).as_deref(), Some("message"), "{text}");
        assert_eq!(seen.await.unwrap(), Vec::<String>::new(), "nothing is sent");
    }

    #[test]
    fn the_schema_says_a_share_needs_a_project() {
        // "Defaults to active scope." left agents with no project in this
        // session to find out from the refusal (share missing_argument
        // project_id, 3 times on 2026-11-03).
        let tool = CoordinationTool::new(ContextStreamClient::new(TestFixtures::test_config()));
        let schema = tool.input_schema();
        let description = schema["properties"]["project_id"]["description"]
            .as_str()
            .expect("project_id is described");
        assert!(description.contains("share"), "{description}");
    }
}

#[cfg(test)]
mod item_id_notice_tests {
    //! ack and dismiss handed the id of a coordination item rather than of a
    //! notice (5 of 26 failed tool calls, 2026-11-25/26): the caller's open
    //! notice about the item is acked or dismissed, and an item with none
    //! says there was nothing to do.
    use super::*;
    use crate::testing::{MockConnections, ServedRequests, TestFixtures, ToolResultAssert};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ITEM: &str = "550e8400-e29b-41d4-a716-446655440000";
    const NOTICE: &str = "660e8400-e29b-41d4-a716-446655440000";
    const OTHER_NOTICE: &str = "22222222-2222-4222-8222-222222222222";

    /// A notice action on the item's id is 404, the item reads, the inbox
    /// lists `notices`, and a notice action on any other id succeeds. Returns
    /// the request lines it saw.
    fn serve(listener: tokio::net::TcpListener, notices: Value) -> ServedRequests<Vec<String>> {
        let (mut connections, done) = MockConnections::new(listener);
        let task = tokio::spawn(async move {
            let mut lines = Vec::new();
            while let Some(mut socket) = connections.accept().await {
                let mut buffer = vec![0u8; 16 * 1024];
                let read = socket.read(&mut buffer).await.expect("read request");
                let request = String::from_utf8_lossy(&buffer[..read]);
                let line = request.lines().next().unwrap_or_default().to_string();
                let (status, body) = if line.contains(&format!("/coordination/notices/{ITEM}/")) {
                    (
                        404,
                        serde_json::json!({"error": {"code": "not_found", "message": "Coordination notice not found"}}),
                    )
                } else if line.contains(&format!("/coordinations/{ITEM}")) {
                    (
                        200,
                        serde_json::json!({"data": {"id": ITEM, "kind": "status", "title": "Deploy coflow-web 85afa2a"}}),
                    )
                } else if line.contains("/coordination/inbox") {
                    (
                        200,
                        serde_json::json!({"data": {"notices": notices.clone(), "items": []}}),
                    )
                } else if line.contains("/coordination/notices/") {
                    (200, serde_json::json!({"data": {"status": "acked"}}))
                } else {
                    (
                        404,
                        serde_json::json!({"error": {"code": "not_found", "message": "not found"}}),
                    )
                };
                let body = body.to_string();
                lines.push(line);
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
            lines
        });
        ServedRequests::new(task, done)
    }

    async fn tool() -> (CoordinationTool, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{}", listener.local_addr().expect("addr"));
        config.api_key = Some("test-key".to_string());
        (
            CoordinationTool::new(ContextStreamClient::new(config)),
            listener,
        )
    }

    fn call(action: &str) -> Value {
        serde_json::json!({"action": action, "notice_id": ITEM,
                           "workspace_id": TestFixtures::workspace_id()})
    }

    #[tokio::test]
    async fn an_item_id_acks_the_callers_notice_about_it() {
        let (tool, listener) = tool().await;
        let seen = serve(
            listener,
            serde_json::json!([
                {"id": NOTICE, "item_id": ITEM, "reason": "Deploy coflow-web 85afa2a"},
                {"id": OTHER_NOTICE, "item_id": "20202020-2020-4020-8020-202020202020"}
            ]),
        );
        let result = tool.execute(call("ack")).await.expect("acked");
        assert!(!result.is_error, "{result:?}");
        let text = result.text();
        assert!(
            text.contains(&format!("Acked coordination notice {NOTICE}")),
            "{text}"
        );
        assert!(text.contains("Deploy coflow-web 85afa2a"), "{text}");
        let lines = seen.await.unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("/coordination/notices/{NOTICE}/ack"))),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains(OTHER_NOTICE)),
            "only the notice about the item is acked: {lines:?}"
        );
    }

    #[tokio::test]
    async fn an_item_id_with_no_open_notice_says_there_was_nothing_to_dismiss() {
        let (tool, listener) = tool().await;
        let seen = serve(listener, serde_json::json!([]));
        let result = tool.execute(call("dismiss")).await.expect("answered");
        assert!(!result.is_error, "{result:?}");
        let text = result.text();
        assert!(text.contains("not a notice"), "{text}");
        assert!(text.contains("nothing to dismiss"), "{text}");
        let lines = seen.await.unwrap();
        assert_eq!(
            lines.iter().filter(|l| l.contains("/dismiss")).count(),
            1,
            "only the first dismiss was sent: {lines:?}"
        );
    }

    #[tokio::test]
    async fn an_item_id_with_notices_in_several_sessions_names_them_and_acks_none() {
        let (tool, listener) = tool().await;
        let seen = serve(
            listener,
            serde_json::json!([
                {"id": NOTICE, "item_id": ITEM},
                {"id": OTHER_NOTICE, "item_id": ITEM}
            ]),
        );
        let error = tool.execute(call("ack")).await.expect_err("refused");
        assert!(
            matches!(
                error,
                Error::Refused {
                    reason: mcp_types::ValidationReason::InvalidValue,
                    ..
                }
            ),
            "{error}"
        );
        let text = error.to_string();
        assert!(
            text.contains(NOTICE) && text.contains(OTHER_NOTICE),
            "{text}"
        );
        let lines = seen.await.unwrap();
        assert!(
            !lines
                .iter()
                .any(|l| l.contains(NOTICE) || l.contains(OTHER_NOTICE)),
            "nothing is acked: {lines:?}"
        );
    }

    #[tokio::test]
    async fn with_the_callers_session_its_notice_about_the_item_is_acked() {
        let (tool, listener) = tool().await;
        let seen = serve(
            listener,
            serde_json::json!([{"id": NOTICE, "item_id": ITEM}]),
        );
        let mut input = call("ack");
        input["session_id"] = serde_json::json!("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
        let result = tool.execute(input).await.expect("acked");
        assert!(!result.is_error, "{result:?}");
        let lines = seen.await.unwrap();
        assert!(
            lines.iter().any(|l| l.contains("/coordination/inbox")
                && l.contains("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")),
            "the inbox is read for the caller's session: {lines:?}"
        );
    }
}

#[cfg(test)]
mod coordination_v3_tests {
    use super::*;
    use crate::testing::{MockConnections, ServedRequests, TestFixtures, ToolResultAssert};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, Clone)]
    struct CapturedHttp {
        request_line: String,
        body: Value,
    }

    fn serve_v3(
        listener: tokio::net::TcpListener,
        handler: impl Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
    ) -> ServedRequests<Vec<CapturedHttp>> {
        let handler = Arc::new(handler);
        let (mut connections, done) = MockConnections::new(listener);
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(mut socket) = connections.accept().await {
                let mut buffer = vec![0u8; 32 * 1024];
                let read = socket.read(&mut buffer).await.expect("read request");
                let raw = String::from_utf8_lossy(&buffer[..read]);
                let request_line = raw.lines().next().unwrap_or_default().to_string();
                let body_str = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                let parsed_body = serde_json::from_str::<Value>(body_str).unwrap_or(Value::Null);
                let (status, resp_body) = handler(&request_line, &parsed_body);
                seen.push(CapturedHttp {
                    request_line,
                    body: parsed_body,
                });
                let payload = resp_body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
            seen
        });
        ServedRequests::new(task, done)
    }

    async fn tool_with_session(
        ws: &str,
        project: Option<&str>,
    ) -> (
        CoordinationTool,
        Arc<mcp_session::SessionManager>,
        tokio::net::TcpListener,
    ) {
        let ws_uuid = Uuid::parse_str(ws).expect("ws uuid");
        let proj_uuid = project.map(|p| Uuid::parse_str(p).expect("proj uuid"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let mut config = TestFixtures::test_config();
        config.api_url = format!("http://{}", listener.local_addr().expect("addr"));
        config.api_key = Some("test-key".to_string());
        let client = ContextStreamClient::new(config.clone());
        let session = Arc::new(mcp_session::SessionManager::new(client.clone(), config));
        session
            .initialize(Some(ws_uuid), proj_uuid, None, None)
            .await;
        (
            CoordinationTool::new(client).with_session(session.clone()),
            session,
            listener,
        )
    }

    #[tokio::test]
    async fn agents_action_lists_own_and_teammates_with_privacy_note() {
        let ws = TestFixtures::workspace_id();
        let (tool, _session, listener) = tool_with_session(&ws, None).await;
        let seen = serve_v3(listener, |line, _| {
            assert!(
                line.starts_with("GET /api/v1/coordination/agents"),
                "{line}"
            );
            (
                200,
                serde_json::json!({
                    "data": {
                        "team_coordination_enabled": true,
                        "member_opt_in": true,
                        "agents": [
                            {
                                "agent_id": "11111111-1111-4111-8111-111111111111",
                                "title": "Lead Architect",
                                "title_source": "explicit",
                                "role": "architect",
                                "status": "working",
                                "is_self": true,
                                "device_name": "macbook-pro",
                                "harness": "claude-code",
                                "repo_name": "mcp-server",
                                "branch": "main"
                            },
                            {
                                "agent_id": "22222222-2222-4222-8222-222222222222",
                                "title_source": "fallback",
                                "fallback_label": "cursor · linux-dev · web/feat-ui",
                                "role": "designer",
                                "status": "online",
                                "is_self": false,
                                "owner_name": "Maya",
                                "device_name": "linux-dev",
                                "harness": "cursor"
                            }
                        ]
                    }
                }),
            )
        });
        let result = tool
            .execute(serde_json::json!({
                "action": "agents",
                "role": "pm",
                "include_team": true,
                "workspace_id": ws
            }))
            .await
            .expect("agents");
        let text = result.text();
        assert!(text.contains("Lead Architect"), "{text}");
        assert!(text.contains("cursor · linux-dev · web/feat-ui"), "{text}");
        assert!(text.contains("owner=Maya"), "{text}");
        assert!(text.contains("transcripts stay owner-only"), "{text}");
        let reqs = seen.await.unwrap();
        assert!(reqs[0].request_line.contains("role=product"), "{reqs:?}");
        assert!(
            reqs[0].request_line.contains("include_team=true"),
            "{reqs:?}"
        );
    }

    #[tokio::test]
    async fn set_title_patches_existing_agent_and_supports_clear_title() {
        let ws = TestFixtures::workspace_id();
        let agent_id = "11111111-1111-4111-8111-111111111111";
        let (tool, session, listener) = tool_with_session(&ws, None).await;
        session
            .set_coordination_identity(Some(agent_id.to_string()), None, None)
            .await;
        let seen = serve_v3(listener, move |line, body| {
            assert!(
                line.starts_with(&format!("PATCH /api/v1/coordination/agents/{agent_id}")),
                "{line}"
            );
            let title = body.get("title").and_then(Value::as_str).unwrap_or("");
            (
                200,
                serde_json::json!({
                    "data": {
                        "agent": {
                            "agent_id": agent_id,
                            "title": if title.is_empty() { Value::Null } else { serde_json::json!(title) },
                            "fallback_label": "claude · dev · repo",
                            "role": body.get("role").cloned().unwrap_or_else(|| serde_json::json!("general")),
                            "team_visible": true
                        }
                    }
                }),
            )
        });
        let result = tool
            .execute(serde_json::json!({
                "action": "set_title",
                "title": "Lead Architect",
                "team_visible": true,
                "workspace_id": ws
            }))
            .await
            .expect("set_title");
        assert!(result.text().contains("Lead Architect"));
        assert!(result.text().contains("role=architect"));
        assert_eq!(
            session.state().await.agent_title.as_deref(),
            Some("Lead Architect")
        );

        // Clearing explicit title sends clear_title=true & empty title and clears SessionState.agent_title.
        let cleared = tool
            .execute(serde_json::json!({
                "action": "set_title",
                "title": "",
                "workspace_id": ws
            }))
            .await
            .expect("clear_title");
        assert!(cleared.text().contains("claude · dev · repo"));
        assert_eq!(
            session.state().await.agent_title,
            None,
            "clearing title must clear cached SessionState.agent_title"
        );

        let reqs = seen.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].body["title"], "Lead Architect");
        assert_eq!(reqs[0].body["role"], "architect");
        assert_eq!(reqs[1].body["title"], "");
        assert_eq!(reqs[1].body["clear_title"], true);
    }

    #[tokio::test]
    async fn send_v3_routes_via_messages_endpoint_with_idempotency_and_validates_target_uuids() {
        let ws = TestFixtures::workspace_id();
        let (tool, _session, listener) = tool_with_session(&ws, None).await;
        let seen = serve_v3(listener, |line, _body| {
            assert!(
                line.starts_with("POST /api/v1/coordination/messages"),
                "{line}"
            );
            (
                200,
                serde_json::json!({
                    "data": {
                        "message": {"id": "33333333-3333-4333-8333-333333333333"},
                        "deliveries": [
                            {
                                "recipient_label": "Design Lead",
                                "device_name": "mac-studio",
                                "state": "queued"
                            }
                        ],
                        "routing": {
                            "used_bison": true,
                            "reason": "Matched designer role on UI worktree"
                        }
                    }
                }),
            )
        });

        // Invalid non-UUID target_agent_ids is rejected client-side before sending.
        let err = tool
            .execute(serde_json::json!({
                "action": "send",
                "subject": "Review API",
                "target_agent_ids": ["not-a-uuid"],
                "workspace_id": ws
            }))
            .await
            .expect_err("invalid target_agent_ids rejected");
        assert!(err.to_string().contains("target_agent_ids"), "{err}");

        let result = tool
            .execute(serde_json::json!({
                "action": "send",
                "mode": "role",
                "target_roles": ["ui-ux", "arch"],
                "subject": "Ship v3",
                "body": "Frozen contract ready",
                "include_team": true,
                "priority": "important",
                "delivery_strategy": "interrupt_now",
                "client_msg_id": "msg-key-1",
                "workspace_id": ws
            }))
            .await
            .expect("send");
        let text = result.text();
        assert!(text.contains("Design Lead@mac-studio [queued]"), "{text}");
        assert!(
            text.contains("Bison routing: Matched designer role"),
            "{text}"
        );
        let reqs = seen.await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].body["target_roles"],
            serde_json::json!(["designer", "architect"])
        );
        assert_eq!(reqs[0].body["client_msg_id"], "msg-key-1");
        assert_eq!(reqs[0].body["include_team"], true);
    }

    #[tokio::test]
    async fn route_preview_messages_and_read_actions_work_with_numeric_cursors() {
        let ws = TestFixtures::workspace_id();
        let notice_id = "44444444-4444-4444-8444-444444444444";
        let (tool, _session, listener) = tool_with_session(&ws, None).await;
        let seen = serve_v3(listener, move |line, _| {
            if line.starts_with("POST /api/v1/coordination/route-preview") {
                (
                    200,
                    serde_json::json!({
                        "data": {
                            "used_bison": true,
                            "resolved_targets": [{"label": "Lead Architect"}],
                            "routing": {"reason": "Matched active schema thread"},
                            "triage": {"priority": "important", "delivery_strategy": "next_turn"}
                        }
                    }),
                )
            } else if line.starts_with("GET /api/v1/coordination/messages") {
                (
                    200,
                    serde_json::json!({
                        "data": {
                            "messages": [
                                {
                                    "id": "55555555-5555-4555-8555-555555555555",
                                    "subject": "Contract frozen",
                                    "priority": "blocking",
                                    "sender": {"agent_title": "Orchestrator"},
                                    "deliveries": [{"recipient_label": "Engineer", "state": "delivered"}]
                                }
                            ],
                            "next_after": 42
                        }
                    }),
                )
            } else if line.starts_with(&format!(
                "POST /api/v1/coordination/notices/{notice_id}/read"
            )) {
                (200, serde_json::json!({"data": {"state": "read"}}))
            } else {
                (404, serde_json::json!({"error": "unexpected"}))
            }
        });

        let preview = tool
            .execute(serde_json::json!({
                "action": "route_preview",
                "mode": "smart",
                "subject": "Who owns schema?",
                "workspace_id": ws
            }))
            .await
            .expect("route_preview");
        assert!(preview
            .text()
            .contains("Route preview (Bison): 1 target(s) [Lead Architect]"));

        let msgs = tool
            .execute(serde_json::json!({
                "action": "messages",
                "workspace_id": ws
            }))
            .await
            .expect("messages");
        assert!(msgs.text().contains("Contract frozen"));
        assert!(msgs.text().contains("Cursor: after=\"42\""));

        let read_res = tool
            .execute(serde_json::json!({
                "action": "read",
                "notice_id": notice_id,
                "workspace_id": ws
            }))
            .await
            .expect("read");
        assert!(read_res.text().contains("as read"));

        let reqs = seen.await.unwrap();
        assert_eq!(reqs.len(), 3);
    }

    #[tokio::test]
    async fn an_agent_asks_for_its_own_cards_by_its_session_and_for_anothers_by_its_id() {
        let ws = TestFixtures::workspace_id();
        let other = "44444444-4444-4444-8444-444444444444";
        let (tool, _session, listener) = tool_with_session(&ws, None).await;
        let seen = serve_v3(listener, |_, _| {
            (
                200,
                serde_json::json!({"data": {"agent_id": "a", "now": [], "next": [{
                    "ticket_id": "55555555-5555-4555-8555-555555555555",
                    "title": "Fix the login", "priority": "urgent", "handed_over_by": "Kaan"
                }]}}),
            )
        });
        let own = tool
            .execute(serde_json::json!({
                "action": "queue", "workspace_id": ws, "session_id": "session one"
            }))
            .await
            .expect("its own cards");
        assert!(own.text().contains("\n1. Fix the login (ticket 55555555-"));
        assert!(own
            .text()
            .contains("Handed over by Kaan, a teammate of your user."));
        tool.execute(serde_json::json!({
            "action": "queue", "workspace_id": ws, "session_id": "session one", "agent_id": other
        }))
        .await
        .expect("another agent's cards");

        let asked: Vec<String> = seen
            .await
            .unwrap()
            .into_iter()
            .map(|request| request.request_line)
            .collect();
        // Nobody wrote to it, so there is nothing to confirm.
        let path = format!("GET /api/v1/tracking/queue?workspace_id={ws}");
        assert_eq!(
            asked,
            [
                format!("{path}&session_id=session%20one HTTP/1.1"),
                format!("{path}&agent_id={other} HTTP/1.1"),
            ]
        );
    }

    // Whoever wrote sees "Read" when the session has asked for it, and not when
    // another agent looks into its queue.
    #[tokio::test]
    async fn a_session_that_asks_for_its_messages_has_read_them() {
        let ws = TestFixtures::workspace_id();
        let other = "44444444-4444-4444-8444-444444444444";
        let (tool, _session, listener) = tool_with_session(&ws, None).await;
        let seen = serve_v3(listener, |_, _| {
            (
                200,
                serde_json::json!({"data": {"agent_id": "a", "now": [], "next": [], "messages": [{
                    "id": "n-1", "words": "Dollars, please.", "at": "2026-12-29T12:13:37Z", "by_you": true,
                    "from": {"id": "u-1", "name": "Olive Reed"}, "ticket": null
                }]}}),
            )
        });
        let own = tool
            .execute(serde_json::json!({
                "action": "queue", "workspace_id": ws, "session_id": "session one"
            }))
            .await
            .expect("its own messages");
        assert!(own.text().contains("\n  Dollars, please.\n"));
        assert!(own.text().contains("shows them that you have read it"));
        let others = tool
            .execute(serde_json::json!({"action": "queue", "workspace_id": ws, "agent_id": other}))
            .await
            .expect("another agent's messages");
        assert!(!others.text().contains("have read it"));

        let seen = seen.await.unwrap();
        let asked: Vec<&str> = seen
            .iter()
            .map(|request| request.request_line.split('?').next().unwrap_or_default())
            .collect();
        assert_eq!(
            asked,
            [
                "GET /api/v1/tracking/queue",
                "POST /api/v1/coordination/deliveries/mark HTTP/1.1",
                "GET /api/v1/tracking/queue",
            ]
        );
        assert_eq!(seen[1].body["notice_ids"], serde_json::json!(["n-1"]));
        assert_eq!(seen[1].body["state"], "acked");
        assert_eq!(seen[1].body["session_id"], "session one");
    }

    #[tokio::test]
    async fn settings_updates_workspace_policy_without_borrowing_project_id_and_updates_member_prefs(
    ) {
        let ws = TestFixtures::workspace_id();
        let proj = TestFixtures::project_id();
        let (tool, _session, listener) = tool_with_session(&ws, Some(&proj)).await;
        let ws_resp = ws.clone();
        let seen = serve_v3(listener, move |line, _| {
            if line.starts_with("PATCH /api/v1/coordination/settings") {
                (
                    200,
                    serde_json::json!({
                        "data": {
                            "enabled": true,
                            "workspace_enabled": true,
                            "team_coordination_enabled": true,
                            "team_scope": "workspace",
                            "bison_routing_enabled": true
                        }
                    }),
                )
            } else if line.starts_with("PUT /api/v1/coordination/preferences") {
                (
                    200,
                    serde_json::json!({
                        "data": {
                            "workspace_id": ws_resp,
                            "share_transcripts": false,
                            "member_preference": {
                                "opted_in": true,
                                "visibility_level": "full_coordination"
                            }
                        }
                    }),
                )
            } else {
                (404, serde_json::json!({"error": "unexpected"}))
            }
        });

        let result = tool
            .execute(serde_json::json!({
                "action": "settings",
                "team_coordination_enabled": true,
                "team_scope": "workspace",
                "bison_routing_enabled": true,
                "member_opt_in": true,
                "visibility_level": "full_coordination"
            }))
            .await
            .expect("settings update");
        let text = result.text();
        assert!(text.contains("team_coordination_enabled=true"), "{text}");
        assert!(text.contains("member_opt_in=true"), "{text}");
        assert!(
            text.contains("visibility_level=full_coordination"),
            "{text}"
        );
        assert!(text.contains("share_transcripts=false"), "{text}");

        let reqs = seen.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0]
            .request_line
            .starts_with("PATCH /api/v1/coordination/settings"));
        assert!(
            reqs[0].body.get("project_id").is_none(),
            "workspace policy PATCH must not borrow active session project_id: {:?}",
            reqs[0].body
        );
        assert!(reqs[1]
            .request_line
            .starts_with("PUT /api/v1/coordination/preferences"));
        assert_eq!(reqs[1].body["opted_in"], true);
    }

    #[test]
    fn preformatted_string_coordination_notices_render_verbatim_and_extract_ids() {
        let notice_id = "11111111-1111-4111-8111-111111111111";
        let line = format!(
            "[COORDINATION] (blocking) Freeze v3 schema — ack via coordination(action=\"ack\", notice_id=\"{notice_id}\")"
        );
        let inbox = serde_json::json!({
            "notices": [line]
        });
        let rendered = format_coordination_notices(&inbox, None, 5);
        assert!(rendered.contains("Freeze v3 schema"), "{rendered}");
        assert!(!rendered.contains("shared context"), "{rendered}");
        assert_eq!(inbox_notice_ids(&inbox, 5), vec![notice_id.to_string()]);
    }
}

#[cfg(test)]
#[path = "coordination_inbox_tests.rs"]
mod inbox_tests;
