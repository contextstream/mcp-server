//! Reminder domain tools: list, active, create, snooze, complete, dismiss.

use async_trait::async_trait;
use mcp_client::{ContextStreamClient, CreateReminderParams, ListRemindersParams};
use mcp_types::{
    tool::{ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

use crate::registry::ToolHandler;
use crate::schema::SchemaBuilder;

// ============================================================================
// Valid Constants
// ============================================================================

/// Valid actions.
const VALID_ACTIONS: &[&str] = &[
    "list", "active", "create", "snooze", "complete", "dismiss", "delete",
];

/// Valid statuses.
const VALID_STATUSES: &[&str] = &["pending", "completed", "dismissed", "snoozed"];

/// Valid priorities.
const VALID_PRIORITIES: &[&str] = &["low", "normal", "high", "urgent"];

/// Valid recurrence patterns.
const VALID_RECURRENCE: &[&str] = &["daily", "weekly", "monthly"];

// ============================================================================
// Unified Reminder Tool
// ============================================================================

/// Input for the unified reminder tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReminderInput {
    pub action: String,
    // Common fields
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub limit: Option<i64>,
    /// list: where the page starts (#459). The API takes a limit only.
    #[serde(default)]
    pub offset: Option<i64>,
    // List/active fields
    pub status: Option<String>,
    pub context: Option<String>,
    // Create fields
    pub title: Option<String>,
    pub content: Option<String>,
    pub remind_at: Option<String>,
    pub priority: Option<String>,
    pub recurrence: Option<String>,
    pub keywords: Option<Vec<String>>,
    // Snooze/complete/dismiss fields
    pub reminder_id: Option<String>,
    pub until: Option<String>,
}

/// Unified reminder tool handler.
pub struct ReminderTool {
    client: ContextStreamClient,
}

impl ReminderTool {
    pub fn new(client: ContextStreamClient) -> Self {
        Self { client }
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

    fn parse_project_id(input: &Option<String>) -> Result<Option<Uuid>> {
        match input {
            Some(s) => {
                Ok(Some(Uuid::parse_str(s).map_err(|_| {
                    Error::Validation("Invalid project_id".to_string())
                })?))
            }
            None => Ok(None),
        }
    }

    fn parse_reminder_id(input: &Option<String>) -> Result<Uuid> {
        match input {
            Some(s) => {
                Uuid::parse_str(s).map_err(|_| Error::Validation("Invalid reminder_id".to_string()))
            }
            None => Err(Error::Validation("reminder_id is required".to_string())),
        }
    }
}

#[async_trait]
impl ToolHandler for ReminderTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let mut input: ReminderInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        // A value outside the advertised enum is refused with the list (#350):
        // the API stored any recurrence as written, and a status filter it does
        // not know listed nothing.
        use crate::input_shape::enum_argument;
        input.status = enum_argument("status", input.status.take(), VALID_STATUSES)
            .map_err(Error::Validation)?;
        input.recurrence = enum_argument("recurrence", input.recurrence.take(), VALID_RECURRENCE)
            .map_err(Error::Validation)?;
        input.priority = enum_argument("priority", input.priority.take(), VALID_PRIORITIES)
            .map_err(Error::Validation)?;

        let action = input.action.to_lowercase();
        let workspace_id = Self::parse_workspace_id(&input.workspace_id)?;
        let project_id = Self::parse_project_id(&input.project_id)?;

        match action.as_str() {
            "list" => {
                // The API takes a limit only, at most 100, so a page from an
                // offset is the first offset + limit with the offset skipped
                // here (#459): offset=2 listed the first reminders again.
                let offset = input.offset.unwrap_or(0).max(0);
                let page_size = input.limit.filter(|limit| *limit > 0).unwrap_or(20);
                if offset > 0 && offset + page_size > REMINDER_LIST_MAX {
                    return Err(Error::Validation(format!(
                        "reminder list reaches the first {REMINDER_LIST_MAX} reminders \
                         (offset + limit at most {REMINDER_LIST_MAX}); narrow it with status, \
                         priority or context."
                    )));
                }
                let params = ListRemindersParams {
                    workspace_id,
                    project_id,
                    status: input.status,
                    context: input.context,
                    priority: input.priority.clone(),
                    limit: if offset > 0 {
                        Some(offset + page_size)
                    } else {
                        input.limit
                    },
                };
                let mut result = self.client.list_reminders(params).await?;
                keep_matching_reminders(
                    &mut result,
                    input.keywords.as_deref(),
                    input.priority.as_deref(),
                );
                if offset > 0 {
                    skip_reminders(&mut result, offset as usize);
                }
                Ok(ToolResult::with_structured(
                    format_reminder_list(&result, false),
                    result,
                ))
            }

            "active" => {
                let mut result = self
                    .client
                    .active_reminders(
                        workspace_id,
                        project_id,
                        input.context.as_deref(),
                        input.limit,
                    )
                    .await?;
                keep_matching_reminders(
                    &mut result,
                    input.keywords.as_deref(),
                    input.priority.as_deref(),
                );
                Ok(ToolResult::with_structured(
                    format_reminder_list(&result, true),
                    result,
                ))
            }

            "create" => {
                let title = input
                    .title
                    .ok_or_else(|| Error::Validation("title is required for create".to_string()))?;
                let remind_at = input.remind_at.ok_or_else(|| {
                    Error::Validation("remind_at is required for create".to_string())
                })?;

                // The API requires content; the schema lets callers omit it,
                // so a reminder without one repeats its title (#262).
                let content = input
                    .content
                    .filter(|content| !content.trim().is_empty())
                    .unwrap_or_else(|| title.clone());
                let params = CreateReminderParams {
                    title,
                    content: Some(content),
                    remind_at,
                    priority: input.priority,
                    recurrence: input.recurrence,
                    keywords: input.keywords,
                    workspace_id,
                    project_id,
                };
                let result = self.client.create_reminder(params).await?;
                Ok(ToolResult::with_structured(
                    format_reminder_created(&result),
                    result,
                ))
            }

            "snooze" => {
                let reminder_id = Self::parse_reminder_id(&input.reminder_id)?;
                let until = input
                    .until
                    .ok_or_else(|| Error::Validation("until is required for snooze".to_string()))?;
                let result = self.client.snooze_reminder(reminder_id, &until).await?;
                Ok(ToolResult::with_structured(
                    format!("Reminder {} snoozed until {}.", reminder_id, until),
                    result,
                ))
            }

            "complete" => {
                let reminder_id = Self::parse_reminder_id(&input.reminder_id)?;
                let result = self.client.complete_reminder(reminder_id).await?;
                Ok(ToolResult::with_structured(
                    format!("Reminder {} completed.", reminder_id),
                    result,
                ))
            }

            "dismiss" => {
                let reminder_id = Self::parse_reminder_id(&input.reminder_id)?;
                let result = self.client.dismiss_reminder(reminder_id).await?;
                Ok(ToolResult::with_structured(
                    format!("Reminder {} dismissed.", reminder_id),
                    result,
                ))
            }

            "delete" => {
                let reminder_id = Self::parse_reminder_id(&input.reminder_id)?;
                let result = self.client.delete_reminder(reminder_id).await?;
                Ok(ToolResult::with_structured(
                    format!("Reminder {} deleted.", reminder_id),
                    result,
                ))
            }

            _ => Err(Error::Validation(format!(
                "Unknown action: {}. Available actions: {}",
                action,
                VALID_ACTIONS.join(", ")
            ))),
        }
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "reminder".to_string(),
            title: "Reminder Operations".to_string(),
            description: "Reminder management. Actions: list (all reminders), active (pending/overdue), create (new reminder), snooze, complete, dismiss. list and active narrow by priority and by keywords (any of them in the title, content or keywords). context() answers do not include reminders: call active to see the ones due.".to_string(),
            category: ToolCategory::Reminders,
            annotations: ToolAnnotations::destructive(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Reminder operations")
            .string_enum("action", "Action to perform", VALID_ACTIONS, true)
            // Common fields
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .integer("limit", "Maximum results", false)
            .integer("offset", "list: where the page starts, with limit", false)
            // List/active fields
            .string_enum("status", "Reminder status filter", VALID_STATUSES, false)
            .string("context", "Context to match relevant reminders", false)
            // Create fields
            .string("title", "Reminder title", false)
            .string(
                "content",
                "Reminder content/description (defaults to the title)",
                false,
            )
            .string("remind_at", "When to remind (ISO 8601 datetime)", false)
            .string_enum(
                "priority",
                "Reminder priority (create), or only reminders of this priority (list/active)",
                VALID_PRIORITIES,
                false,
            )
            .string_enum("recurrence", "Recurrence pattern", VALID_RECURRENCE, false)
            .array(
                "keywords",
                "Keywords for matching (create), or only reminders with any of them in the title, content or keywords (list/active)",
                "string",
                false,
            )
            // Snooze/complete/dismiss fields
            .uuid(
                "reminder_id",
                "Reminder ID (for snooze/complete/dismiss/delete)",
                false,
            )
            .string("until", "Snooze until (ISO 8601 datetime)", false)
            .build()
    }
}

// ============================================================================
// Rendering helpers
//
// Many MCP clients drop/mis-render structured_content, so the human-readable
// text MUST carry the reminder id + key fields — otherwise created reminders
// can never be targeted by snooze/complete/dismiss (which require reminder_id).
// ============================================================================

/// Pull a non-empty string field from a reminder JSON object.
fn reminder_field<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

/// Render a single reminder object as a one-line summary including its id.
fn format_reminder_object(obj: &Value) -> String {
    let title = reminder_field(obj, "title")
        .or_else(|| reminder_field(obj, "content"))
        .unwrap_or("(untitled)");
    let mut line = format!("**{}**", title);
    if let Some(id) = reminder_field(obj, "id").or_else(|| reminder_field(obj, "reminder_id")) {
        line.push_str(&format!(" (id: {})", id));
    }
    let mut meta: Vec<String> = Vec::new();
    if let Some(status) = reminder_field(obj, "status") {
        meta.push(status.to_string());
    }
    if let Some(remind_at) = reminder_field(obj, "remind_at") {
        meta.push(format!("due {}", remind_at));
    }
    if reminder_field(obj, "status") == Some("snoozed") {
        if let Some(until) = reminder_field(obj, "snoozed_until") {
            meta.push(format!("snoozed until {}", until));
        }
    }
    if let Some(priority) = reminder_field(obj, "priority") {
        meta.push(format!("[{}]", priority));
    }
    if !meta.is_empty() {
        line.push_str(&format!(" — {}", meta.join(", ")));
    }
    line
}

/// Unwrap a single reminder object from common envelopes.
fn reminder_object(result: &Value) -> &Value {
    result
        .get("reminder")
        .or_else(|| result.get("data"))
        .unwrap_or(result)
}

/// Extract the reminder array from common envelopes (bare array / {items|reminders|data}).
/// The most reminders the API lists in one call.
const REMINDER_LIST_MAX: i64 = 100;

/// Drop the first `offset` reminders of a list response (#459).
fn skip_reminders(result: &mut Value, offset: usize) {
    let items = if result.is_array() {
        result.as_array_mut()
    } else {
        ["items", "reminders", "data"]
            .into_iter()
            .find(|key| result.get(*key).is_some_and(Value::is_array))
            .and_then(|key| result.get_mut(key))
            .and_then(Value::as_array_mut)
    };
    if let Some(items) = items {
        items.drain(..offset.min(items.len()));
    }
}

fn reminder_items(result: &Value) -> Vec<&Value> {
    if let Some(arr) = result.as_array() {
        return arr.iter().collect();
    }
    for key in ["items", "reminders", "data"] {
        if let Some(arr) = result.get(key).and_then(|v| v.as_array()) {
            return arr.iter().collect();
        }
    }
    Vec::new()
}

/// Keep the reminders that match `keywords` (any of them in the title,
/// content, keywords or context tags, ignoring case) and `priority` (#426).
/// The API filters neither on `active`, and not keywords on `list`.
fn keep_matching_reminders(
    result: &mut Value,
    keywords: Option<&[String]>,
    priority: Option<&str>,
) {
    let keywords: Vec<String> = keywords
        .unwrap_or(&[])
        .iter()
        .map(|keyword| keyword.trim().to_lowercase())
        .filter(|keyword| !keyword.is_empty())
        .collect();
    if keywords.is_empty() && priority.is_none() {
        return;
    }
    let keep = |reminder: &Value| {
        let priority_matches = priority.is_none_or(|wanted| {
            reminder_field(reminder, "priority").is_some_and(|got| got.eq_ignore_ascii_case(wanted))
        });
        let mut text = String::new();
        for field in ["title", "content"] {
            text.push_str(&reminder_field(reminder, field).unwrap_or("").to_lowercase());
            text.push('\n');
        }
        for field in ["keywords", "context_tags"] {
            for value in reminder
                .get(field)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                text.push_str(&value.as_str().unwrap_or("").to_lowercase());
                text.push('\n');
            }
        }
        priority_matches && (keywords.is_empty() || keywords.iter().any(|k| text.contains(k)))
    };
    if let Some(items) = result.as_array_mut() {
        items.retain(keep);
        return;
    }
    for key in ["items", "reminders", "data"] {
        if let Some(items) = result.get_mut(key).and_then(Value::as_array_mut) {
            items.retain(keep);
            return;
        }
    }
}

/// Render a reminder list/active result as numbered lines, each carrying its id.
fn format_reminder_list(result: &Value, active: bool) -> String {
    let items = reminder_items(result);
    if items.is_empty() {
        return if active {
            "No active reminders.".to_string()
        } else {
            "No reminders found.".to_string()
        };
    }
    let mut out = format!(
        "Found {} {}reminder(s):\n\n",
        items.len(),
        if active { "active " } else { "" }
    );
    for (i, obj) in items.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", i + 1, format_reminder_object(obj)));
    }
    out.trim_end().to_string()
}

/// Render a create result, surfacing the new reminder's id.
fn format_reminder_created(result: &Value) -> String {
    format!(
        "Reminder created: {}",
        format_reminder_object(reminder_object(result))
    )
}

/// Register all reminder tools.
pub fn register_reminder_tools(
    registry: &mut crate::registry::ToolRegistry,
    client: ContextStreamClient,
) {
    registry.register("reminder", Arc::new(ReminderTool::new(client)));
}

#[cfg(test)]
#[path = "reminder_tests.rs"]
mod tests;
