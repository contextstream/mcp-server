//! Integration domain tools: Slack, GitHub, Notion operations, and the
//! connected apps behind the integration runtime (`integrations_apps.rs`).

use async_trait::async_trait;
use mcp_client::{
    ContextStreamClient, IntegrationActivityParams, IntegrationSearchParams,
    NotionCreateDatabaseParams, NotionCreatePageParams, NotionQueryDatabaseParams,
    NotionSearchPagesParams, NotionSort, NotionUpdatePageParams,
};
use mcp_session::SessionManager;
use mcp_types::{
    tool::{ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

use super::display_title::one_line;
use crate::registry::ToolHandler;
use crate::schema::SchemaBuilder;

// ============================================================================
// Valid Constants
// ============================================================================

/// Valid providers.
const VALID_PROVIDERS: &[&str] = &[
    "slack",
    "github",
    "notion",
    "linear",
    "jira",
    "figma",
    "microsoft",
    "google_workspace",
    "dropbox",
    "box",
    "all",
];

/// What `status` says (#398): one provider's state and any error the API
/// keeps for it, or, for `all`, each integration's state and the providers
/// that are not connected.
fn integration_status_text(provider: &str, result: &Value) -> String {
    let line = |item: &Value| {
        let field = |key: &str| {
            item.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        let status = field("status").unwrap_or("unknown").replace('_', " ");
        match field("error_message") {
            Some(error) => format!("{status} — {error}"),
            None => status,
        }
    };
    if provider != "all" {
        return format!("{provider} integration status: {}.", line(result));
    }
    let items = result.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut text = format!("Integration status ({}):", items.len());
    let mut listed = Vec::new();
    for item in items {
        let name = item
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        listed.push(name);
        text.push_str(&format!("\n- {name}: {}", line(item)));
    }
    let missing: Vec<&str> = VALID_PROVIDERS
        .iter()
        .copied()
        .filter(|name| *name != "all" && !listed.contains(name))
        .collect();
    if !missing.is_empty() {
        text.push_str(&format!("\nNot connected: {}.", missing.join(", ")));
    }
    text
}

/// Providers whose content `search` can reach.
const SEARCHABLE_PROVIDERS: &[&str] = &["slack", "github", "all"];

/// Results in a search answer: a bare list, or `{results: [...]}` (cross-source).
fn search_result_count(result: &Value) -> usize {
    let payload = result.get("data").unwrap_or(result);
    payload
        .as_array()
        .or_else(|| payload.get("results").and_then(Value::as_array))
        .map_or(0, Vec::len)
}

/// The most rows an answer lists in its text.
const MAX_LISTED_ROWS: usize = 50;
/// The most characters of one field a row shows.
const MAX_FIELD_CHARS: usize = 200;
/// The most characters of a page's or a record's own text.
const MAX_BODY_CHARS: usize = 20_000;

fn clipped(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// The rows of an answer: a bare list, `{items|results|rows: [...]}`, or
/// knowledge's `{decisions, lessons, facts}`.
fn result_rows(result: &Value) -> Vec<&Value> {
    let payload = result.get("data").unwrap_or(result);
    if let Some(rows) = payload.as_array() {
        return rows.iter().collect();
    }
    for key in ["items", "results", "rows"] {
        if let Some(rows) = payload.get(key).and_then(Value::as_array) {
            return rows.iter().collect();
        }
    }
    ["decisions", "lessons", "facts"]
        .iter()
        .filter_map(|key| payload.get(*key).and_then(Value::as_array))
        .flatten()
        .collect()
}

/// One row: what it is called, then what tells it apart and finds it again.
fn row_text(row: &Value) -> String {
    let field = |keys: &[&str]| {
        keys.iter().find_map(|key| match row.get(*key)? {
            Value::String(text) if !text.trim().is_empty() => {
                Some(clipped(&one_line(text), MAX_FIELD_CHARS))
            }
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
    };
    let mut text = field(&[
        "title",
        "full_name",
        "display_name",
        "name",
        "username",
        "summary",
        "text",
        "content_preview",
        "content",
        "message",
    ])
    .unwrap_or_else(|| "(untitled)".to_string());
    if let Some(identifier) = field(&["identifier", "key", "number"]) {
        if !text.contains(&identifier) {
            text = format!("{identifier} {text}");
        }
    }
    for key in ["status", "state", "priority", "assignee"] {
        if let Some(value) = field(&[key]) {
            text.push_str(&format!(" · {key}: {value}"));
        }
    }
    if let Some(at) = field(&[
        "occurred_at",
        "last_edited_time",
        "updated_at",
        "created_at",
    ]) {
        text.push_str(&format!(" · {at}"));
    }
    if let Some(id) = field(&["page_id", "id", "channel_id"]) {
        text.push_str(&format!(" (id: {id})"));
    }
    if let Some(url) = field(&["url", "html_url", "permalink"]) {
        text.push_str(&format!(" {url}"));
    }
    // A database row keeps what it holds in `properties`.
    if let Some(properties) = row.get("properties").filter(|value| value.is_object()) {
        text.push_str(&format!(
            "\n  properties: {}",
            clipped(&properties.to_string(), MAX_FIELD_CHARS * 3)
        ));
    }
    text
}

fn push_rows(text: &mut String, rows: &[&Value]) {
    for row in rows.iter().take(MAX_LISTED_ROWS) {
        text.push_str(&format!("\n- {}", row_text(row)));
    }
    if rows.len() > MAX_LISTED_ROWS {
        text.push_str(&format!(
            "\n... and {} more; pass a smaller limit or narrow the request.",
            rows.len() - MAX_LISTED_ROWS
        ));
    }
}

/// "Found N things." and the things. Most clients are sent the text alone, so
/// a count by itself told them nothing they could use.
fn found_text(what: &str, result: &Value) -> String {
    let rows = result_rows(result);
    let mut text = format!("Found {} {what}.", rows.len());
    push_rows(&mut text, &rows);
    text
}

/// A single record as `name: value` lines, one level into its objects.
fn fields_text(headline: &str, result: &Value) -> String {
    let payload = result.get("data").unwrap_or(result);
    let mut text = headline.to_string();
    let mut push = |name: &str, value: &Value| {
        let shown = match value {
            Value::Null => return,
            Value::String(value) if value.contains('\n') => {
                format!(
                    "\n{}",
                    super::display_title::quoted_body(&clipped(value, MAX_BODY_CHARS))
                )
            }
            Value::String(value) => clipped(value, MAX_BODY_CHARS),
            Value::Array(rows) => format!("{} item(s)", rows.len()),
            Value::Object(_) => clipped(&value.to_string(), MAX_FIELD_CHARS * 3),
            other => other.to_string(),
        };
        text.push_str(&format!("\n{name}: {shown}"));
    };
    for (key, value) in payload.as_object().into_iter().flatten() {
        match value.as_object() {
            Some(inner) if !inner.is_empty() && key != "properties" => {
                for (name, value) in inner {
                    push(&format!("{key}.{name}"), value);
                }
            }
            _ => push(key, value),
        }
    }
    text
}

/// Valid actions.
const VALID_ACTIONS: &[&str] = &[
    "status",
    "search",
    "stats",
    "activity",
    "contributors",
    "knowledge",
    "summary",
    "channels",
    "discussions",
    "sync_users",
    "repos",
    "issues",
    "create_page",
    "create_database",
    "list_databases",
    "search_pages",
    "get_page",
    "query_database",
    "update_page",
    "team_activity",
    "team_search",
    "files",
    "connected",
    "apps",
    "find",
    "read",
    "capabilities",
    "edit",
];

/// Valid Notion event types.
const VALID_NOTION_EVENT_TYPES: &[&str] = &[
    "NotionTask",
    "NotionMeeting",
    "NotionWiki",
    "NotionBugReport",
    "NotionFeature",
    "NotionJournal",
    "NotionPage",
];

// ============================================================================
// Unified Integration Tool
// ============================================================================

/// Input for the unified integration tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationInput {
    pub provider: String,
    pub action: String,
    // Common fields
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub query: Option<String>,
    pub limit: Option<i64>,
    pub days: Option<i64>,
    // Activity fields
    pub since: Option<String>,
    pub until: Option<String>,
    pub database_id: Option<String>,
    // Knowledge fields
    pub node_type: Option<String>,
    // Summary fields
    pub max_tokens: Option<i64>,
    // Notion page fields
    pub title: Option<String>,
    pub content: Option<String>,
    pub parent_page_id: Option<String>,
    pub parent_database_id: Option<String>,
    pub page_id: Option<String>,
    pub properties: Option<Value>,
    // Linear/Jira filter fields
    pub team_id: Option<String>,
    pub assignee: Option<String>,
    pub project_key: Option<String>,
    pub issue_type: Option<String>,
    pub file_key: Option<String>,
    pub figma_project_id: Option<String>,
    // Notion search_pages fields
    pub event_type: Option<String>,
    pub status: Option<String>,
    pub priority: Option<String>,
    pub has_due_date: Option<bool>,
    pub tags: Option<String>,
    // Notion database fields
    pub description: Option<String>,
    pub filter: Option<Value>,
    pub sorts: Option<Vec<NotionSortInput>>,
    // Connected app fields (apps, find, read, capabilities, edit)
    pub reference_id: Option<String>,
    pub connection_id: Option<String>,
    pub resource_id: Option<String>,
    pub resource_type: Option<String>,
    pub mime_type: Option<String>,
    pub container: Option<String>,
    pub operation: Option<String>,
    pub arguments: Option<Value>,
    pub base_revisions: Option<Value>,
    pub idempotency_key: Option<String>,
    /// The session id `init` returned. An edit is recorded under it; a client
    /// that keeps no state between calls must pass it.
    pub session_id: Option<String>,
}

/// Sort input for Notion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotionSortInput {
    pub property: String,
    pub direction: String,
}

/// Unified integration tool handler.
pub struct IntegrationTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
}

impl IntegrationTool {
    pub fn new(client: ContextStreamClient, session: Arc<SessionManager>) -> Self {
        Self { client, session }
    }

    fn parse_workspace_id(input: &Option<String>) -> Result<Option<Uuid>> {
        match input {
            Some(s) => {
                Ok(Some(Uuid::parse_str(s).map_err(|_| {
                    Error::Validation("Invalid workspace_id".to_string())
                })?))
            }
            None => Ok(None),
        }
    }
}

/// Routing summary advertised as the tool description (<= 1024 chars).
const INTEGRATION_TOOL_DESCRIPTION: &str = "Integration operations for Slack, GitHub, Notion, Linear, Jira and Figma, and for the apps a person connected: Microsoft 365, Google Workspace, Dropbox, Box, Slack, Notion, Linear and Figma. Provider: slack, github, notion, linear, jira, figma, microsoft, google_workspace, dropbox, box, all.\n\nConnected apps: apps (what is connected and whether agents may edit), find (search items by name across apps), read (an attached item by reference_id, or an item find returned), capabilities (an app's operations and their arguments), edit (change an item; applies when the person allows agent edits; on a conflict read again and retry).\n\nOther actions: status, search, stats, activity, contributors, knowledge, summary, connected, channels, discussions, repos, issues, files, Notion pages and databases (create_page, get_page, update_page, search_pages, query_database, create_database, list_databases), team_activity, team_search. Full action reference, with each action's fields and filters: the `action` parameter.";

/// Complete tool reference, advertised on the main parameter; see
/// The connected-apps actions, which answer through the integration runtime
/// with their own errors.
const APP_ACTIONS: &[&str] = &["apps", "find", "read", "capabilities", "edit"];

/// The providers the API routes each generic read action for (#458): any
/// other pair answered a bare "HTTP 404 error". `all` reads activity by
/// fanning out, and summary and knowledge from the cross-source routes.
const GENERIC_ACTION_PROVIDERS: &[(&str, &[&str])] = &[
    (
        "stats",
        &["slack", "github", "notion", "linear", "jira", "figma"],
    ),
    (
        "activity",
        &[
            "slack", "github", "notion", "linear", "jira", "figma", "all",
        ],
    ),
    ("contributors", &["slack", "github"]),
    ("knowledge", &["slack", "github", "notion", "all"]),
    ("summary", &["slack", "github", "notion", "all"]),
];

/// "<action> is not available for <provider>" for a known provider that the
/// API does not route the action for, as `repos` and `files` already say.
fn generic_action_problem(provider: &str, action: &str) -> Option<String> {
    let (_, providers) = GENERIC_ACTION_PROVIDERS
        .iter()
        .find(|(name, _)| *name == action)?;
    if !VALID_PROVIDERS.contains(&provider) || providers.contains(&provider) {
        return None;
    }
    Some(format!(
        "{action} is not available for {provider}; it is available for {}.",
        providers.join(", ")
    ))
}

/// A provider that is not connected, or not enabled, is an answer in words,
/// not an HTTP status (#458): "HTTP error (503): GitHub integration is not
/// connected …" after 7 s of retries, "HTTP error (404): Notion integration
/// not found", "HTTP error (403): External integrations are not enabled yet".
fn integration_unavailable_text(provider: &str, error: &Error) -> Option<String> {
    let Error::Http {
        status, message, ..
    } = error
    else {
        return None;
    };
    let lower = message.to_ascii_lowercase();
    let name = if provider.is_empty() {
        "This integration"
    } else {
        provider
    };
    match status {
        503 if lower.contains("is not connected") => Some(message.trim().to_string()),
        404 if lower.contains("integration not found") => Some(format!(
            "{name} is not connected for this workspace. Connect it in the dashboard (Settings > Integrations)."
        )),
        403 if lower.contains("not enabled yet") => Some(format!(
            "{name} is not available yet: external integrations are not enabled for this account."
        )),
        _ => None,
    }
}

/// [`crate::schema::with_full_reference`].
const INTEGRATION_TOOL_REFERENCE: &str = "Integration operations for Slack, GitHub, Notion, Linear, Jira, and Figma, plus connected apps (Microsoft 365 Word/Excel/OneDrive, Google Workspace Docs/Sheets/Drive, Dropbox, Box, Slack, Notion, Linear, Figma). Provider: slack, github, notion, linear, jira, figma, microsoft, google_workspace, dropbox, box, all. Connected apps: apps (what is connected and whether agents may edit), find (live search by name; query), read (reference_id from an attached item, or connection_id + resource_id with the resource_type/mime_type/container find returned, or connection_id + operation + arguments), capabilities (operations and their arguments; connection_id), edit (connection_id + operation + arguments + session_id, the id init returned when the client keeps no state between calls; applies when the person allows agent edits and returns a receipt; on a conflict read again and retry). Actions: status, search, stats, activity, contributors, knowledge, summary, connected (list connected integrations), channels (slack), discussions (slack), repos (github), issues (github/linear/jira), files (figma), create_page (notion), create_database (notion), list_databases (notion), search_pages (notion), get_page (notion), query_database (notion), update_page (notion), team_activity (team-only), team_search (team-only cross-provider search). Linear filters: team_id, status, priority, assignee. Jira filters: project_key, status, priority, issue_type, assignee. Figma filters: figma_project_id.";

impl IntegrationTool {
    async fn execute_action(&self, input: Value) -> Result<ToolResult> {
        let input: IntegrationInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;

        let provider = input.provider.to_lowercase();
        let action = input.action.to_lowercase();
        let workspace_id = Self::parse_workspace_id(&input.workspace_id)?;

        match action.as_str() {
            // Connected apps, through the integration runtime.
            "apps" | "find" | "read" | "capabilities" | "edit" => {
                apps::run(&self.client, &self.session, &input, &provider, &action).await
            }

            // Common actions (all providers)
            "status" => {
                // A provider outside the list is refused by name, not with
                // the API's "not enabled yet" (#398).
                if !VALID_PROVIDERS.contains(&provider.trim()) {
                    return Err(Error::Validation(format!(
                        "provider \"{}\" is not one of: {}.",
                        input.provider,
                        VALID_PROVIDERS.join(", ")
                    )));
                }
                let provider = provider.trim();
                let result = match self.client.integration_status(provider, workspace_id).await {
                    Ok(result) => result,
                    // A provider that was never connected has no integration
                    // row, and the API answers 404 (#398).
                    Err(Error::Http { status: 404, .. }) if provider != "all" => {
                        serde_json::json!({
                            "provider": provider,
                            "status": "not_connected",
                        })
                    }
                    Err(error) => return Err(error),
                };
                let text = integration_status_text(provider, &result);
                Ok(ToolResult::with_structured(text, result))
            }

            "search" => {
                let query = input
                    .query
                    .ok_or_else(|| Error::Validation("query is required for search".to_string()))?;
                // The API searches Slack and GitHub content (#275).
                if !SEARCHABLE_PROVIDERS.contains(&provider.as_str()) {
                    return Err(Error::Validation(format!(
                        "search covers slack, github, or all connected sources (provider=\"all\"); \
                         {provider} content is not searchable here. Use action=\"activity\" or \
                         action=\"status\" for {provider}."
                    )));
                }
                let params = IntegrationSearchParams {
                    provider: provider.clone(),
                    query,
                    workspace_id,
                    limit: input.limit,
                };
                let result = self.client.integration_search(params).await?;
                let mut text = format!(
                    "Found {} results from {}.",
                    search_result_count(&result),
                    provider
                );
                push_rows(&mut text, &result_rows(&result));
                Ok(ToolResult::with_structured(text, result))
            }

            "stats" => {
                let result = self
                    .client
                    .integration_stats(&provider, workspace_id, input.days)
                    .await?;
                Ok(ToolResult::with_structured(
                    fields_text(&format!("{provider} stats:"), &result),
                    result,
                ))
            }

            // The API has no team activity of its own for integrations: a
            // workspace's integration activity is already its whole team's.
            "activity" | "team_activity" => {
                if action == "team_activity" && !self.session.team_features_enabled().await {
                    return Err(Error::Validation(
                        "team_activity requires team mode with an active team membership. Switch with session(action=\"set_account_mode\", account_mode=\"team\").".to_string(),
                    ));
                }
                // The backend exposes per-provider GET activity routes only;
                // there is no aggregate "all" route, so fan out client-side for
                // "all" and merge the per-provider results best-effort.
                if provider == "all" {
                    let providers = ["slack", "github", "notion", "linear", "jira", "figma"];
                    let mut items: Vec<Value> = Vec::new();
                    let mut errors: Vec<String> = Vec::new();
                    for p in providers {
                        let params = IntegrationActivityParams {
                            provider: p.to_string(),
                            workspace_id,
                            database_id: input.database_id.clone(),
                            since: input.since.clone(),
                            until: input.until.clone(),
                            limit: input.limit,
                        };
                        match self.client.integration_activity(params).await {
                            Ok(result) => {
                                if let Some(arr) = result.as_array() {
                                    items.extend(arr.iter().cloned());
                                } else if !result.is_null() {
                                    items.push(result);
                                }
                            }
                            Err(e) => errors.push(format!("{}: {}", p, e)),
                        }
                    }
                    let mut text = format!(
                        "Found {} activity item(s) across {} providers{}.",
                        items.len(),
                        providers.len(),
                        if errors.is_empty() {
                            String::new()
                        } else {
                            format!(" ({} not connected/errored)", errors.len())
                        }
                    );
                    push_rows(&mut text, &items.iter().collect::<Vec<_>>());
                    Ok(ToolResult::with_structured(
                        text,
                        serde_json::json!({ "items": items, "errors": errors }),
                    ))
                } else {
                    let params = IntegrationActivityParams {
                        provider: provider.clone(),
                        workspace_id,
                        database_id: input.database_id.clone(),
                        since: input.since.clone(),
                        until: input.until.clone(),
                        limit: input.limit,
                    };
                    let result = self.client.integration_activity(params).await?;
                    Ok(ToolResult::with_structured(
                        found_text("activity items", &result),
                        result,
                    ))
                }
            }

            "contributors" => {
                let result = self
                    .client
                    .integration_contributors(&provider, workspace_id, input.limit)
                    .await?;
                Ok(ToolResult::with_structured(
                    found_text("contributors", &result),
                    result,
                ))
            }

            "knowledge" => {
                let result = self
                    .client
                    .integration_knowledge(
                        &provider,
                        workspace_id,
                        input.node_type.as_deref(),
                        input.limit,
                    )
                    .await?;
                Ok(ToolResult::with_structured(
                    found_text("knowledge items", &result),
                    result,
                ))
            }

            "summary" => {
                let result = self
                    .client
                    .integration_summary(&provider, workspace_id, input.days, input.max_tokens)
                    .await?;
                Ok(ToolResult::with_structured(
                    format_integration_summary(&provider, &result),
                    result,
                ))
            }

            // Slack-specific actions
            "channels" => {
                if provider != "slack" {
                    return Err(Error::Validation(
                        "channels action is only for Slack".to_string(),
                    ));
                }
                let result = self
                    .client
                    .integration_slack_channels(workspace_id, input.limit)
                    .await?;
                Ok(ToolResult::with_structured(
                    found_text("Slack channels", &result),
                    result,
                ))
            }

            "discussions" => {
                if provider != "slack" {
                    return Err(Error::Validation(
                        "discussions action is only for Slack".to_string(),
                    ));
                }
                let result = self
                    .client
                    .integration_slack_discussions(workspace_id, input.limit)
                    .await?;
                Ok(ToolResult::with_structured(
                    found_text("Slack discussions", &result),
                    result,
                ))
            }

            "sync_users" => {
                if provider != "slack" {
                    return Err(Error::Validation(
                        "sync_users action is only for Slack".to_string(),
                    ));
                }
                let result = self
                    .client
                    .integration_slack_sync_users(workspace_id)
                    .await?;
                Ok(ToolResult::with_structured(
                    "Slack users synced.".to_string(),
                    result,
                ))
            }

            // GitHub-specific actions
            "repos" => {
                if provider != "github" {
                    return Err(Error::Validation(
                        "repos action is only for GitHub".to_string(),
                    ));
                }
                let result = self
                    .client
                    .integration_github_repos(workspace_id, input.limit)
                    .await?;
                Ok(ToolResult::with_structured(
                    found_text("GitHub repos", &result),
                    result,
                ))
            }

            "issues" => match provider.as_str() {
                "github" => {
                    let result = self
                        .client
                        .integration_github_issues(workspace_id, input.limit)
                        .await?;
                    Ok(ToolResult::with_structured(
                        found_text("GitHub issues", &result),
                        result,
                    ))
                }
                "linear" => {
                    let result = self
                        .client
                        .integration_linear_issues(
                            workspace_id,
                            input.team_id.as_deref(),
                            input.status.as_deref(),
                            input.priority.as_deref(),
                            input.assignee.as_deref(),
                            input.limit,
                        )
                        .await?;
                    Ok(ToolResult::with_structured(
                        found_text("Linear issues", &result),
                        result,
                    ))
                }
                "jira" => {
                    let result = self
                        .client
                        .integration_jira_issues(
                            workspace_id,
                            input.project_key.as_deref(),
                            input.status.as_deref(),
                            input.priority.as_deref(),
                            input.issue_type.as_deref(),
                            input.assignee.as_deref(),
                            input.limit,
                        )
                        .await?;
                    Ok(ToolResult::with_structured(
                        found_text("Jira issues", &result),
                        result,
                    ))
                }
                _ => Err(Error::Validation(
                    "issues action is only for GitHub, Linear, or Jira".to_string(),
                )),
            },

            "files" => {
                if provider != "figma" {
                    return Err(Error::Validation(
                        "files action is only for Figma".to_string(),
                    ));
                }
                let result = self
                    .client
                    .integration_figma_files(
                        workspace_id,
                        input.figma_project_id.as_deref(),
                        input.limit,
                    )
                    .await?;
                Ok(ToolResult::with_structured(
                    found_text("Figma files", &result),
                    result,
                ))
            }

            // Notion-specific actions
            "create_page" => {
                if provider != "notion" {
                    return Err(Error::Validation(
                        "create_page action is only for Notion".to_string(),
                    ));
                }
                let title = input.title.ok_or_else(|| {
                    Error::Validation("title is required for create_page".to_string())
                })?;
                let params = NotionCreatePageParams {
                    title,
                    content: input.content,
                    parent_page_id: input.parent_page_id,
                    parent_database_id: input.parent_database_id,
                    workspace_id,
                };
                let result = self.client.integration_notion_create_page(params).await?;
                Ok(ToolResult::with_structured(
                    "Notion page created.".to_string(),
                    result,
                ))
            }

            "get_page" => {
                if provider != "notion" {
                    return Err(Error::Validation(
                        "get_page action is only for Notion".to_string(),
                    ));
                }
                let page_id = input.page_id.ok_or_else(|| {
                    Error::Validation("page_id is required for get_page".to_string())
                })?;
                let result = self
                    .client
                    .integration_notion_get_page(&page_id, workspace_id)
                    .await?;
                Ok(ToolResult::with_structured(
                    fields_text(&format!("Notion page {page_id}:"), &result),
                    result,
                ))
            }

            "update_page" => {
                if provider != "notion" {
                    return Err(Error::Validation(
                        "update_page action is only for Notion".to_string(),
                    ));
                }
                let page_id = input.page_id.ok_or_else(|| {
                    Error::Validation("page_id is required for update_page".to_string())
                })?;
                let params = NotionUpdatePageParams {
                    page_id: page_id.clone(),
                    title: input.title,
                    content: input.content,
                    properties: input.properties,
                    workspace_id,
                };
                let result = self.client.integration_notion_update_page(params).await?;
                Ok(ToolResult::with_structured(
                    format!("Updated Notion page: {}", page_id),
                    result,
                ))
            }

            "search_pages" => {
                if provider != "notion" {
                    return Err(Error::Validation(
                        "search_pages action is only for Notion".to_string(),
                    ));
                }
                // The API searches pages by text and database only (#458).
                let unsupported = [
                    ("event_type", input.event_type.is_some()),
                    ("status", input.status.is_some()),
                    ("priority", input.priority.is_some()),
                    ("has_due_date", input.has_due_date.is_some()),
                    ("tags", input.tags.is_some()),
                ]
                .iter()
                .filter(|(_, given)| *given)
                .map(|(name, _)| *name)
                .collect::<Vec<_>>();
                if !unsupported.is_empty() {
                    return Err(Error::Validation(format!(
                        "search_pages filters by query and database_id only; {} {} not supported. \
                         Use query_database with a database_id to filter by its properties.",
                        unsupported.join(", "),
                        if unsupported.len() == 1 { "is" } else { "are" }
                    )));
                }
                let params = NotionSearchPagesParams {
                    query: input.query,
                    database_id: input.database_id,
                    event_type: input.event_type,
                    status: input.status,
                    priority: input.priority,
                    has_due_date: input.has_due_date,
                    tags: input.tags,
                    workspace_id,
                    limit: input.limit,
                };
                let result = self.client.integration_notion_search_pages(params).await?;
                Ok(ToolResult::with_structured(
                    found_text("Notion pages", &result),
                    result,
                ))
            }

            "create_database" => {
                if provider != "notion" {
                    return Err(Error::Validation(
                        "create_database action is only for Notion".to_string(),
                    ));
                }
                let title = input.title.ok_or_else(|| {
                    Error::Validation("title is required for create_database".to_string())
                })?;
                let params = NotionCreateDatabaseParams {
                    title,
                    description: input.description,
                    parent_page_id: input.parent_page_id,
                    workspace_id,
                };
                let result = self
                    .client
                    .integration_notion_create_database(params)
                    .await?;
                Ok(ToolResult::with_structured(
                    "Notion database created.".to_string(),
                    result,
                ))
            }

            "list_databases" => {
                if provider != "notion" {
                    return Err(Error::Validation(
                        "list_databases action is only for Notion".to_string(),
                    ));
                }
                let result = self
                    .client
                    .integration_notion_list_databases(workspace_id, input.limit)
                    .await?;
                Ok(ToolResult::with_structured(
                    found_text("Notion databases", &result),
                    result,
                ))
            }

            "query_database" => {
                if provider != "notion" {
                    return Err(Error::Validation(
                        "query_database action is only for Notion".to_string(),
                    ));
                }
                let database_id = input.database_id.ok_or_else(|| {
                    Error::Validation("database_id is required for query_database".to_string())
                })?;
                let sorts = input.sorts.map(|s| {
                    s.into_iter()
                        .map(|sort| NotionSort {
                            property: sort.property,
                            direction: sort.direction,
                        })
                        .collect()
                });
                let params = NotionQueryDatabaseParams {
                    database_id,
                    filter: input.filter,
                    sorts,
                    workspace_id,
                    limit: input.limit,
                };
                let result = self
                    .client
                    .integration_notion_query_database(params)
                    .await?;
                Ok(ToolResult::with_structured(
                    found_text("database rows", &result),
                    result,
                ))
            }

            "team_search" => {
                if !self.session.team_features_enabled().await {
                    return Err(Error::Validation(
                        "team_search requires team mode. Cross-provider search aggregates results from all connected integrations (Linear + Jira + GitHub + Slack + Notion + Figma).".to_string(),
                    ));
                }
                let query = input.query.ok_or_else(|| {
                    Error::Validation("query is required for team_search".to_string())
                })?;
                let params = IntegrationSearchParams {
                    provider: "all".to_string(),
                    query,
                    workspace_id,
                    limit: input.limit,
                };
                let result = self.client.integration_search(params).await?;
                let mut text = format!(
                    "Cross-provider team search: {} results from all connected integrations.",
                    search_result_count(&result)
                );
                push_rows(&mut text, &result_rows(&result));
                Ok(ToolResult::with_structured(text, result))
            }

            "connected" => {
                let result = self.client.integration_status("all", workspace_id).await?;
                let connected: Vec<&str> = result
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter(|item| {
                                item.get("status")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s == "connected" || s == "syncing")
                                    .unwrap_or(false)
                            })
                            .filter_map(|item| item.get("provider").and_then(|v| v.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                let is_team = self.session.team_features_enabled().await;
                let text = if connected.is_empty() {
                    "No integrations connected. Use the dashboard to connect GitHub, Linear, Jira, Slack, Notion, or Figma.".to_string()
                } else {
                    let mut msg = format!("Connected integrations: {}.", connected.join(", "));
                    if is_team {
                        msg.push_str(" Team features available: team_activity, team_search (cross-provider).");
                    }
                    msg
                };
                Ok(ToolResult::with_structured(text, result))
            }

            _ => Err(Error::Validation(format!(
                "Unknown action: {}. Available actions: {}",
                action,
                VALID_ACTIONS.join(", ")
            ))),
        }
    }
}

#[async_trait]
impl ToolHandler for IntegrationTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let field = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_str)
                .map(|value| value.trim().to_ascii_lowercase())
                .unwrap_or_default()
        };
        let (provider, action) = (field("provider"), field("action"));
        if let Some(problem) = generic_action_problem(&provider, &action) {
            return Err(Error::Validation(problem));
        }
        if APP_ACTIONS.contains(&action.as_str()) {
            return self.execute_action(input).await;
        }
        match self.execute_action(input).await {
            Err(error) => match integration_unavailable_text(&provider, &error) {
                Some(text) => Ok(ToolResult::error(text)),
                None => Err(error),
            },
            answer => answer,
        }
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "integration".to_string(),
            title: "Integration Operations".to_string(),
            description: INTEGRATION_TOOL_DESCRIPTION.to_string(),
            category: ToolCategory::Integrations,
            annotations: ToolAnnotations::destructive(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Integration operations")
            .string_enum("provider", "Integration provider", VALID_PROVIDERS, true)
            .string_enum(
                "action",
                &crate::schema::with_full_reference(
                    "Action to perform",
                    INTEGRATION_TOOL_REFERENCE,
                ),
                VALID_ACTIONS,
                true,
            )
            // Common fields
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .string("query", "Search query", false)
            .integer("limit", "Maximum results", false)
            .integer("days", "Number of days for stats/summary", false)
            // Activity fields
            .string("since", "Start date (ISO 8601)", false)
            .string("until", "End date (ISO 8601)", false)
            .string("database_id", "Notion database ID", false)
            // Knowledge fields
            .string("node_type", "Node type filter", false)
            // Summary fields
            .integer("max_tokens", "Maximum tokens for summary", false)
            // Notion page fields
            .string("title", "Page/database title", false)
            .string("content", "Page content (Markdown)", false)
            .string("parent_page_id", "Parent page ID", false)
            .string("parent_database_id", "Parent database ID", false)
            .string("page_id", "Page ID", false)
            .object("properties", "Page properties", false)
            // Notion search_pages fields
            .string_enum(
                "event_type",
                "Notion content type",
                VALID_NOTION_EVENT_TYPES,
                false,
            )
            .string(
                "status",
                "Status filter (e.g., 'Done', 'In Progress')",
                false,
            )
            .string(
                "priority",
                "Priority filter (e.g., 'High', 'Medium', 'Low')",
                false,
            )
            .boolean("has_due_date", "Filter by due date presence", false)
            .string("tags", "Tags filter (comma-separated)", false)
            // Notion database fields
            .string("description", "Database description", false)
            .object("filter", "Query filter", false)
            .array("sorts", "Sort order", "object", false)
            // Linear/Jira/Figma fields
            .string("team_id", "Linear team ID filter", false)
            .string("assignee", "Assignee filter (Linear/Jira)", false)
            .string("project_key", "Jira project key (e.g. 'ENG')", false)
            .string(
                "issue_type",
                "Jira issue type (Bug, Story, Task, Epic)",
                false,
            )
            .string("file_key", "Figma file key", false)
            .string("figma_project_id", "Figma project ID filter", false)
            // Connected app fields
            .uuid("reference_id", "Attached item reference (read)", false)
            .uuid(
                "connection_id",
                "Connected app account (apps lists them)",
                false,
            )
            .string("resource_id", "Item id from find", false)
            .string(
                "resource_type",
                "Item type from find (file, channel, issue, page)",
                false,
            )
            .string("mime_type", "Item mime type from find", false)
            .string(
                "container",
                "Item container from find (a Microsoft drive id)",
                false,
            )
            .string(
                "operation",
                "Operation id from capabilities (read or edit)",
                false,
            )
            .object(
                "arguments",
                "Operation arguments, as capabilities describes",
                false,
            )
            .object(
                "base_revisions",
                "Revisions the edit expects, by item id",
                false,
            )
            .string(
                "idempotency_key",
                "Reuse to retry the same edit safely",
                false,
            )
            .string(
                "session_id",
                "Session id init returned (edit; pass it when the client keeps no state)",
                false,
            )
            .build()
    }
}

/// Register all integration tools.
pub fn register_integration_tools(
    registry: &mut crate::registry::ToolRegistry,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
) {
    registry.register(
        "integration",
        Arc::new(IntegrationTool::new(client, session)),
    );
}

#[path = "integrations_apps.rs"]
mod apps;

#[cfg(test)]
#[path = "integrations_tests.rs"]
mod tests;

/// The summary as text (#466): "all summary retrieved." was all an agent
/// saw over stdio, with the period, sources, counts and topics only in the
/// structured content.
fn format_integration_summary(provider: &str, result: &Value) -> String {
    let data = result
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(result);
    let int = |value: &Value, key: &str| value.get(key).and_then(Value::as_i64).unwrap_or(0);
    let strings = |value: &Value, key: &str| -> Vec<String> {
        value
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(one_line)
            .collect()
    };
    if let Some(text) = data.get("summary_text").and_then(Value::as_str) {
        return format!("{provider} summary: {}", one_line(text.trim()));
    }
    if let Some(insights) = data.get("combined_insights") {
        let sources = strings(data, "sources_included");
        let topics = strings(insights, "key_topics");
        let mut text = format!(
            "Cross-source summary, last {} days (sources: {}): {} activity events, {} decisions, {} lessons; {}.",
            int(data, "period_days"),
            if sources.is_empty() { "none".to_string() } else { sources.join(", ") },
            int(insights, "total_activity_events"),
            int(insights, "decisions_extracted"),
            int(insights, "lessons_extracted"),
            if topics.is_empty() {
                "no key topics".to_string()
            } else {
                format!("key topics: {}", topics.join(", "))
            },
        );
        if let Some(github) = data.get("github").filter(|section| section.is_object()) {
            text.push_str(&format!(
                "\nGitHub: {} issues, {} PRs, {} releases, {} comments.",
                int(github, "total_issues"),
                int(github, "total_prs"),
                int(github, "total_releases"),
                int(github, "total_comments"),
            ));
            for repo in github
                .get("top_repos")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .take(5)
            {
                text.push_str(&format!(
                    "\n- {}: {} issues, {} PRs, {} comments",
                    one_line(repo.get("repo").and_then(Value::as_str).unwrap_or("?")),
                    int(repo, "issues"),
                    int(repo, "prs"),
                    int(repo, "comments"),
                ));
            }
        }
        if let Some(slack) = data.get("slack").filter(|section| section.is_object()) {
            text.push_str(&format!(
                "\nSlack: {} messages, {} threads, {} active users.",
                int(slack, "total_messages"),
                int(slack, "total_threads"),
                int(slack, "active_users"),
            ));
            for channel in slack
                .get("top_channels")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .take(5)
            {
                text.push_str(&format!(
                    "\n- #{}: {} messages, {} threads",
                    one_line(
                        channel
                            .get("channel")
                            .and_then(Value::as_str)
                            .unwrap_or("?")
                    ),
                    int(channel, "messages"),
                    int(channel, "threads"),
                ));
            }
        }
        let decisions: Vec<String> = ["github", "slack"]
            .iter()
            .filter_map(|key| data.get(*key))
            .flat_map(|section| strings(section, "recent_decisions"))
            .take(5)
            .collect();
        if !decisions.is_empty() {
            text.push_str("\nRecent decisions:");
            for decision in decisions {
                text.push_str(&format!("\n- {decision}"));
            }
        }
        return text;
    }
    if let Some(overview) = data.get("overview").and_then(Value::as_object) {
        let period = data.get("period");
        let days = period
            .and_then(|period| period.get("days"))
            .and_then(Value::as_i64);
        let counts: Vec<String> = overview
            .iter()
            .filter_map(|(key, value)| {
                value
                    .as_i64()
                    .map(|count| format!("{} {count}", key.replace('_', " ")))
            })
            .collect();
        let mut text = match days {
            Some(days) => format!("{provider} summary, last {days} days: "),
            None => format!("{provider} summary: "),
        };
        text.push_str(&if counts.is_empty() {
            "no counts".to_string()
        } else {
            counts.join(", ")
        });
        text.push('.');
        let highlights = data
            .get("knowledge_extracted")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("title").and_then(Value::as_str))
            .map(one_line)
            .take(5)
            .collect::<Vec<_>>();
        if !highlights.is_empty() {
            text.push_str("\nKnowledge extracted:");
            for title in highlights {
                text.push_str(&format!("\n- {title}"));
            }
        }
        return text;
    }
    format!("{provider} summary retrieved.")
}
