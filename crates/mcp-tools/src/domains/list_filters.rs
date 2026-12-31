//! What each list of the memory tool can be filtered by.
//!
//! A filter that a list dropped read as applied: asked for the team's docs, an
//! agent got its user's private ones among them and could repeat one as the
//! team's (ticket 39fc3063). So a list applies a filter it is given, or refuses
//! the call and names the filter.

use super::display_title::one_line;
use super::memory::MemoryInput;
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use mcp_client::RowFilter;
use mcp_types::{Error, Result};

const TODO_STATUSES: &[&str] = &["pending", "completed"];

/// The filters a list applies, or `None` for an action that is no list.
fn applied_by(action: &str) -> Option<&'static [&'static str]> {
    Some(match action {
        "list_nodes" => &[
            "node_type",
            // Refused by the list itself, which names the way to filter by it.
            "status",
            "is_personal",
            "created_after",
            "created_before",
            "updated_after",
            "updated_before",
        ],
        "list_events" => &[
            "event_type",
            "is_personal",
            "created_after",
            "created_before",
        ],
        "list_tasks" | "team_tasks" => &[
            "query",
            "task_status",
            "priority",
            "plan_id",
            "is_personal",
            "created_after",
            "created_before",
            "due_after",
            "due_before",
            "completed_after",
            "completed_before",
        ],
        "list_todos" | "team_todos" => &[
            "query",
            "todo_status",
            "todo_priority",
            "scope",
            "is_personal",
            "created_after",
            "created_before",
            "updated_after",
            "updated_before",
            "due_after",
            "due_before",
            "completed_after",
            "completed_before",
        ],
        "list_diagrams" | "team_diagrams" => &["diagram_type", "is_personal"],
        "list_docs" => &["query", "doc_type", "is_personal"],
        "team_docs" => &["doc_type", "is_personal"],
        "list_transcripts" => &["started_after", "started_before"],
        "team_discussions" | "team_transcript_topics" => &["query", "is_personal"],
        "decisions" => &["query", "category", "status", "since", "source"],
        _ => return None,
    })
}

/// The filters a call gives, by name. A blank one and "all" ask for nothing.
/// `session_id` and `client_name` are not here: many clients send them with
/// every call.
fn given(input: &MemoryInput) -> Vec<&'static str> {
    let texts = [
        ("query", &input.query),
        ("node_type", &input.node_type),
        ("event_type", &input.event_type),
        ("doc_type", &input.doc_type),
        ("diagram_type", &input.diagram_type),
        ("status", &input.status),
        ("task_status", &input.task_status),
        ("todo_status", &input.todo_status),
        ("priority", &input.priority),
        ("todo_priority", &input.todo_priority),
        ("plan_id", &input.plan_id),
        ("plan_step_id", &input.plan_step_id),
        ("scope", &input.scope),
        ("category", &input.category),
        ("since", &input.since),
        ("source", &input.source),
        ("created_after", &input.created_after),
        ("created_before", &input.created_before),
        ("updated_after", &input.updated_after),
        ("updated_before", &input.updated_before),
        ("due_after", &input.due_after),
        ("due_before", &input.due_before),
        ("completed_after", &input.completed_after),
        ("completed_before", &input.completed_before),
        ("started_after", &input.started_after),
        ("started_before", &input.started_before),
    ];
    let mut given: Vec<&'static str> = texts
        .into_iter()
        .filter(|(name, value)| {
            let value = value.as_deref().map(str::trim).unwrap_or_default();
            !value.is_empty() && (*name == "query" || !value.eq_ignore_ascii_case("all"))
        })
        .map(|(name, _)| name)
        .collect();
    if input.is_personal.is_some() {
        given.push("is_personal");
    }
    given
}

/// Takes `status` for a todo's or a task's own status, and refuses a filter the
/// list would drop. Nothing has been read by then.
pub(super) fn check(action: &str, input: &mut MemoryInput) -> Result<()> {
    let Some(applied) = applied_by(action) else {
        return Ok(());
    };
    match action {
        "list_todos" | "team_todos" => {
            take_status(action, "todo_status", TODO_STATUSES, input)?;
            take_priority(action, "todo_priority", &mut input.todo_priority)?;
        }
        "list_tasks" | "team_tasks" => {
            take_status(
                action,
                "task_status",
                super::memory::VALID_TASK_STATUSES,
                input,
            )?;
            take_priority(action, "priority", &mut input.priority)?;
        }
        "list_docs" | "team_docs" => {
            let types = super::memory::VALID_DOC_TYPES;
            take_type(action, "doc_type", types, &mut input.doc_type)?;
        }
        "list_diagrams" | "team_diagrams" => {
            let types = super::memory::VALID_DIAGRAM_TYPES;
            take_type(action, "diagram_type", types, &mut input.diagram_type)?;
        }
        _ => {}
    }
    let dropped: Vec<&str> = given(input)
        .into_iter()
        .filter(|name| !applied.contains(name))
        .filter(|name| !(action == "decisions" && says_decision(input, name)))
        .collect();
    if let Some(first) = dropped.first() {
        return Err(Error::Validation(format!(
            "{action} does not filter by {}, so nothing was listed. It filters by {}.{}",
            dropped.join(", "),
            applied
                .iter()
                .copied()
                .filter(|name| (action, *name) != ("list_nodes", "status"))
                .collect::<Vec<_>>()
                .join(", "),
            instead(action, first)
        )));
    }
    if action.starts_with("team_") && input.is_personal == Some(true) {
        return Err(Error::Validation(format!(
            "{action} lists what the team sees, so is_personal=true has nothing in it.{}",
            match action {
                "team_tasks" | "team_todos" | "team_docs" | "team_diagrams" => format!(
                    " For your own private ones use memory(action=\"{}\", is_personal=true).",
                    action.replacen("team_", "list_", 1)
                ),
                _ => String::new(),
            }
        )));
    }
    if matches!(action, "list_todos" | "team_todos") {
        check_todo_scope(action, input)?;
    }
    Ok(())
}

/// Whether the type given beside `decisions` is the one it lists anyway.
fn says_decision(input: &MemoryInput, name: &str) -> bool {
    let kind = match name {
        "node_type" => &input.node_type,
        "event_type" => &input.event_type,
        _ => return false,
    };
    (kind.as_deref()).is_some_and(|kind| kind.trim().eq_ignore_ascii_case("decision"))
}

/// Where the filter a list lacks can be had.
fn instead(action: &str, filter: &str) -> &'static str {
    match (action, filter) {
        ("list_todos" | "team_todos", "priority") => " For a todo it is todo_priority.",
        ("list_todos" | "team_todos", "task_status") => " For a todo it is todo_status.",
        ("list_tasks" | "team_tasks", "todo_priority") => " For a task it is priority.",
        ("list_tasks" | "team_tasks", "todo_status") => " For a task it is task_status.",
        ("list_nodes" | "list_events", "query") => {
            " To look for words use memory(action=\"search\", query=\"...\")."
        }
        ("list_transcripts", "query") => {
            " To look for words use memory(action=\"search_transcripts\", query=\"...\")."
        }
        ("team_docs", "query") => {
            " To look for words use memory(action=\"list_docs\", query=\"...\", is_personal=false) with the workspace_id."
        }
        ("decisions", "is_personal") => {
            " For only private or only team decisions use memory(action=\"list_nodes\", node_type=\"decision\") with is_personal."
        }
        ("decisions", "created_after") => " Its lower bound is since.",
        ("list_events" | "list_docs", "status") => {
            " For decisions by status use memory(action=\"decisions\")."
        }
        ("list_todos" | "team_todos" | "decisions", _) => "",
        (_, "scope") => " For only private or only team items it is is_personal.",
        _ => "",
    }
}

/// `status` belongs to the decisions. A todo or task list dropped it and gave
/// the pending ones for "completed" too.
fn take_status(
    action: &str,
    own_name: &str,
    accepted: &[&str],
    input: &mut MemoryInput,
) -> Result<()> {
    let of_a_todo = own_name == "todo_status";
    let own = if of_a_todo {
        &mut input.todo_status
    } else {
        &mut input.task_status
    };
    let stated = |value: &Option<String>| {
        let value = value.as_deref().map(str::trim).unwrap_or_default();
        (!value.is_empty() && !value.eq_ignore_ascii_case("all"))
            .then(|| value.to_ascii_lowercase())
    };
    let known = |value: &str| {
        if of_a_todo {
            accepted.contains(&value)
        } else {
            // The API takes several, with commas between them.
            value.split(',').all(|one| accepted.contains(&one.trim()))
        }
    };
    let general = stated(&input.status);
    let named = stated(own);
    for (name, value) in [("status", &general), (own_name, &named)] {
        if let Some(value) = value.as_deref().filter(|value| !known(value)) {
            return Err(Error::Validation(format!(
                "{action} has no {name} \"{}\", so nothing was listed. Pass {own_name} as one of: {}.",
                one_line(value),
                accepted.join(", ")
            )));
        }
    }
    if let (Some(general), Some(named)) = (&general, &named) {
        if general != named {
            return Err(Error::Validation(format!(
                "{action} got status \"{general}\" and {own_name} \"{named}\", so nothing was listed. Pass {own_name} alone."
            )));
        }
    }
    *own = named.or(general);
    input.status = None;
    Ok(())
}

/// The API compares a task's priority letter by letter, so "High" and "P1"
/// found nothing, and drops one it does not know from a list of todos.
fn take_priority(action: &str, name: &str, given: &mut Option<String>) -> Result<()> {
    let accepted = super::memory::VALID_TODO_PRIORITIES;
    let priority = (given.as_deref())
        .map(|priority| priority.trim().to_ascii_lowercase())
        .filter(|priority| !priority.is_empty() && priority != "all");
    if let Some(unknown) = (priority.as_deref()).filter(|value| !accepted.contains(value)) {
        return Err(Error::Validation(format!(
            "{action} has no {name} \"{}\", so nothing was listed. Pass one of: {}.",
            one_line(unknown),
            accepted.join(", ")
        )));
    }
    *given = priority;
    Ok(())
}

/// Other names the API knows a doc type by. "on-call" and "on call" are taken
/// for `on_call`, as in the names of the schema.
const DOC_TYPE_NAMES: &[&str] = &[
    "retrospective",
    "releasenotes",
    "userstory",
    "story",
    "designspec",
    "oncall",
    "on_call",
    "qanda",
    "qna",
    "q&a",
    "styleguide",
];

/// The API drops a doc or diagram type it does not know and lists every type.
fn take_type(
    action: &str,
    name: &str,
    accepted: &[&str],
    given: &mut Option<String>,
) -> Result<()> {
    let asked = (given.take())
        .map(|kind| kind.trim().to_ascii_lowercase())
        .filter(|kind| !kind.is_empty() && kind != "all");
    let other_name = (asked.as_deref())
        .filter(|_| name == "doc_type")
        .map(|kind| kind.replace(['-', ' '], "_"))
        .filter(|kind| DOC_TYPE_NAMES.contains(&kind.as_str()));
    *given = match (other_name, asked) {
        (Some(kind), _) => Some(kind),
        (None, asked) => {
            crate::input_shape::enum_argument(name, asked.map(|kind| one_line(&kind)), accepted)
                .map_err(|said| Error::Validation(format!("{action} listed nothing: {said}")))?
        }
    };
    Ok(())
}

/// The API goes by a todo list's `scope` and drops `is_personal` beside it.
fn check_todo_scope(action: &str, input: &mut MemoryInput) -> Result<()> {
    let scope = (input.scope.as_deref())
        .map(|scope| scope.trim().to_ascii_lowercase())
        .filter(|scope| !scope.is_empty());
    let stated = match action {
        "team_todos" => Some(false),
        _ => input.is_personal,
    };
    let of_scope = match scope.as_deref() {
        Some("personal") => Some(true),
        Some("team") => Some(false),
        // Of the caller's own account: no team's.
        Some("account") if action == "team_todos" => Some(true),
        _ => None,
    };
    if let (Some(stated), Some(of_scope)) = (stated, of_scope) {
        if stated != of_scope {
            return Err(Error::Validation(format!(
                "{action} got scope=\"{}\", which contradicts {}, so nothing was listed. Pass one of the two.",
                scope.unwrap_or_default(),
                if action == "team_todos" {
                    "a list of the team's todos".to_string()
                } else {
                    format!("is_personal={stated}")
                }
            )));
        }
    }
    if scope.as_deref() == Some("all") && stated.is_some() {
        input.scope = None;
    }
    Ok(())
}

/// The visibility and the times a list of nodes or events is asked for. The
/// events list of the API drops a time it cannot read, so it is read here.
pub(super) fn rows(input: &MemoryInput, is_personal: Option<bool>) -> Result<RowFilter> {
    Ok(RowFilter {
        is_personal,
        created_after: time("created_after", &input.created_after, false)?,
        created_before: time("created_before", &input.created_before, true)?,
        updated_after: time("updated_after", &input.updated_after, false)?,
        updated_before: time("updated_before", &input.updated_before, true)?,
    })
}

/// A time with its zone, or a day (UTC): from its start, or to its end.
fn time(name: &str, value: &Option<String>, to_the_end: bool) -> Result<Option<DateTime<Utc>>> {
    let Some(value) = (value.as_deref().map(str::trim)).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if let Ok(time) = DateTime::parse_from_rfc3339(value) {
        return Ok(Some(time.with_timezone(&Utc)));
    }
    let of_day = if to_the_end {
        NaiveTime::from_hms_milli_opt(23, 59, 59, 999)
    } else {
        Some(NaiveTime::MIN)
    };
    match (NaiveDate::parse_from_str(value, "%Y-%m-%d"), of_day) {
        (Ok(day), Some(of_day)) => Ok(Some(day.and_time(of_day).and_utc())),
        _ => Err(Error::Validation(format!(
            "{name} \"{}\" is no time, so nothing was listed. Pass a day (2027-01-05) or a time with its zone (2027-01-05T17:00:00Z).",
            one_line(value)
        ))),
    }
}

#[cfg(test)]
#[path = "list_filters_tests.rs"]
mod tests;
