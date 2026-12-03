//! What `init` answers by default.
//!
//! An `init` answer stays in the conversation for every later model call, so
//! by default it holds what a session's next calls use: the resolved ids and
//! scope, the resume hint, anything wrong with the scope, and the newest
//! lessons and decisions, each cut short, within [`INIT_DEFAULT_TOKEN_BUDGET`].
//! Everything else the API sent (the project brief, the products of the
//! account, reminders, whole lesson records, integrations) is returned when
//! the caller passes `detail="full"`, which gives the answer exactly as it was
//! before this module.

use serde_json::{json, Map, Value};

/// Tokens the structured default answer may take, by this module's estimate.
pub(crate) const INIT_DEFAULT_TOKEN_BUDGET: usize = 600;

const MAX_LESSONS: usize = 3;
const MAX_DECISIONS: usize = 3;
const TITLE_CHARS: usize = 120;
const LESSON_CHARS: usize = 240;
const ALERT_CHARS: usize = 400;
const CONTEXT_CHARS: usize = 800;
/// Tokens `relevant_context` may take on top of [`INIT_DEFAULT_TOKEN_BUDGET`].
/// The API sends up to three rows that answer the context hint: an id, a
/// kind, a title of at most 80 characters, a date, a personal flag and an
/// excerpt of at most 300. Each excerpt is cut to
/// [`RELEVANT_EXCERPT_CHARS`] here, which makes three rows about 290 tokens
/// (up to 380 by the three-bytes-a-token estimate used where the tokenizer is
/// not loaded, which the allowance must also hold). An answer with the field
/// is at most 1,000 tokens and in practice about 850; one without, 600.
pub(crate) const RELEVANT_CONTEXT_TOKEN_BUDGET: usize = 400;
/// Characters of a `relevant_context` row's excerpt in the default answer.
const RELEVANT_EXCERPT_CHARS: usize = 160;
/// Room kept for the `more` line, which names the fields left out.
const MORE_LINE_TOKENS: usize = 100;

/// How much of its answer an `init` call asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitDetail {
    /// The default: ids, scope, resume hint, short lessons and decisions.
    Compact,
    /// The whole answer.
    Full,
}

impl InitDetail {
    /// `detail` as a caller gives it; none is the default.
    pub(crate) fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None => Ok(Self::Compact),
            Some(value) if value.eq_ignore_ascii_case("compact") => Ok(Self::Compact),
            Some(value) if value.eq_ignore_ascii_case("full") => Ok(Self::Full),
            Some(other) => Err(format!(
                "detail must be \"compact\" or \"full\", not \"{other}\""
            )),
        }
    }
}

/// Tokens of `text` when the exact tokenizer is not loaded (it is loaded only
/// where the wire budget is enforced exactly). An answer of ids and short
/// sentences is about 3 bytes a token: a UUID is 36 bytes and some 22 tokens,
/// English about 4.5 bytes a token.
pub(crate) fn proxy_tokens(text: &str) -> usize {
    text.len().div_ceil(3)
}

fn estimated_tokens(text: &str) -> usize {
    crate::wire_tokens::measure_utf8(text.as_bytes(), "init_answer")
        .map(|measured| measured.exact_tokens)
        .unwrap_or_else(|| proxy_tokens(text))
}

/// `text` cut to `max` characters on a character boundary, with an ellipsis
/// when something was cut.
fn short(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

fn text_of<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The name of a workspace or project record, and its id unless the answer
/// already carries that id as `resolved_id` (its `workspace_id` or
/// `project_id`).
fn name_of(record: &Value, resolved_id: Option<&Value>) -> Option<Value> {
    let mut kept = Map::new();
    if let Some(id) = record.get("id").filter(|id| !id.is_null()) {
        if resolved_id != Some(id) {
            kept.insert("id".to_string(), id.clone());
        }
    }
    if let Some(name) = record.get("name").filter(|name| !name.is_null()) {
        kept.insert("name".to_string(), name.clone());
    }
    (!kept.is_empty()).then_some(Value::Object(kept))
}

/// The working set as the hooks read it: each project's id and name.
fn working_set_ids(view: &Value) -> Option<Value> {
    let entry = |record: &Value| {
        let mut kept = Map::new();
        for key in ["project_id", "project_name"] {
            if let Some(value) = record.get(key).filter(|value| !value.is_null()) {
                kept.insert(key.to_string(), value.clone());
            }
        }
        Value::Object(kept)
    };
    let related: Vec<Value> = view
        .get("related")
        .and_then(Value::as_array)
        .map(|entries| entries.iter().map(entry).collect())
        .unwrap_or_default();
    if related.is_empty() {
        return None;
    }
    Some(json!({
        "primary": view.get("primary").map(entry).unwrap_or(Value::Null),
        "related": related,
    }))
}

/// A lesson as one short record. The API sends lessons as
/// `lesson_warnings[].lesson` or as `high_priority_lessons[]`.
fn lesson_entry(record: &Value) -> Option<Value> {
    let lesson = record.get("lesson").unwrap_or(record);
    let title = text_of(lesson, &["title"])?;
    let mut entry = Map::new();
    entry.insert("title".to_string(), json!(short(title, TITLE_CHARS)));
    if let Some(prevention) = text_of(lesson, &["prevention"]) {
        entry.insert(
            "prevention".to_string(),
            json!(short(prevention, LESSON_CHARS)),
        );
    }
    if let Some(severity) = text_of(lesson, &["severity"]) {
        entry.insert("severity".to_string(), json!(severity));
    }
    Some(Value::Object(entry))
}

/// A decision as its title and the start of its id (a record is found again
/// by the first eight characters of its id).
fn decision_entry(record: &Value) -> Option<Value> {
    let title = text_of(record, &["title", "summary"])?;
    let mut entry = Map::new();
    if let Some(id) = text_of(record, &["id"]) {
        entry.insert(
            "id".to_string(),
            json!(id.chars().take(8).collect::<String>()),
        );
    }
    entry.insert("title".to_string(), json!(short(title, TITLE_CHARS)));
    Some(Value::Object(entry))
}

fn is_present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        _ => true,
    }
}

/// The default structured answer for `full`, the answer `init` assembled.
pub(crate) fn compact_structured(full: &Value) -> Value {
    compact_structured_with(full, INIT_DEFAULT_TOKEN_BUDGET, estimated_tokens)
}

/// [`compact_structured`] with the budget and the token estimate given.
///
/// What a session's next calls and ContextStream's hooks read is always kept:
/// the ids, the session id and resume hint, the run identity, a version
/// notice, a post-compaction restore, a project routing or scope that is not
/// settled or was repaired, whether the index is ready, the scope alerts and
/// the working set's ids. Lessons and decisions, in turn, then the start of a
/// context pack are added while they fit `budget`. `more` names every field
/// of `full` that was left out or cut.
pub(crate) fn compact_structured_with(
    full: &Value,
    budget: usize,
    estimate: fn(&str) -> usize,
) -> Value {
    let Some(source) = full.as_object() else {
        return full.clone();
    };
    let mut kept = Map::new();
    let mut cut: Vec<&str> = Vec::new();

    for key in [
        "workspace_id",
        "project_id",
        "session_id",
        "folder_path",
        "cached",
        "resume_hint",
        "run_progress",
        "version_notice",
        "post_compact_restore",
        "post_compact_restore_error",
        // What init found wrong with the scope it was given, and what it did.
        "scope_resolution",
        "scope_repairs",
        "repository_url_ignored",
        "project_relations",
        // Whether search can be relied on for this checkout.
        "canonical_index_ready",
        "checkout_scope_confirmed",
    ] {
        if let Some(value) = source.get(key).filter(|value| is_present(value)) {
            kept.insert(key.to_string(), value.clone());
        }
    }
    for (key, id_key) in [("workspace", "workspace_id"), ("project", "project_id")] {
        if let Some(record) = source
            .get(key)
            .and_then(|record| name_of(record, source.get(id_key)))
        {
            kept.insert(key.to_string(), record);
        }
    }
    // A scope that resolved cleanly says nothing the ids do not.
    if let Some(routing) = source.get("project_routing") {
        if routing.get("status").and_then(Value::as_str) != Some("confirmed") && is_present(routing)
        {
            kept.insert("project_routing".to_string(), routing.clone());
        }
    }
    if let Some(scope) = source.get("resolved_scope") {
        if scope.get("project_scope_status").and_then(Value::as_str) != Some("resolved")
            && is_present(scope)
        {
            kept.insert("resolved_scope".to_string(), scope.clone());
        }
    }
    // A brief that is ready is reference data; one that is missing asks this
    // session to write it.
    if let Some(brief) = source.get("project_brief") {
        if brief.get("status").and_then(Value::as_str) != Some("ready") && is_present(brief) {
            kept.insert("project_brief".to_string(), brief.clone());
        }
    }
    if let Some(alerts) = source.get("scope_alerts").and_then(Value::as_array) {
        let alerts: Vec<Value> = alerts
            .iter()
            .filter_map(Value::as_str)
            .map(|alert| json!(short(alert, ALERT_CHARS)))
            .collect();
        if !alerts.is_empty() {
            kept.insert("scope_alerts".to_string(), Value::Array(alerts));
        }
    }
    if let Some(view) = source.get("working_set").and_then(working_set_ids) {
        kept.insert("working_set".to_string(), view);
    }
    if let Some(count) = source
        .get("overdue_reminders_count")
        .and_then(Value::as_u64)
        .filter(|count| *count > 0)
    {
        kept.insert("overdue_reminders_count".to_string(), json!(count));
    }

    // What is added while it fits, an item at a time. The closing `more`
    // line is written last, so its room is set aside here.
    let fits = |kept: &Map<String, Value>| {
        estimate(&Value::Object(kept.clone()).to_string()) + MORE_LINE_TOKENS <= budget
    };
    let lessons: Vec<Value> = ["lesson_warnings", "high_priority_lessons"]
        .iter()
        .filter_map(|key| source.get(*key).and_then(Value::as_array))
        .flatten()
        .filter_map(lesson_entry)
        .collect();
    let decisions: Vec<Value> = source
        .get("recent_decisions")
        .and_then(Value::as_array)
        .map(|records| records.iter().filter_map(decision_entry).collect())
        .unwrap_or_default();
    // A lesson, then a decision, then the next lesson: neither list takes the
    // room of the other. A list stops at its first entry that does not fit.
    let lists = [
        (
            "lessons",
            &["lesson_warnings", "high_priority_lessons"][..],
            lessons,
            MAX_LESSONS,
        ),
        (
            "recent_decisions",
            &["recent_decisions"][..],
            decisions,
            MAX_DECISIONS,
        ),
    ];
    let mut full_lists = [false; 2];
    for round in 0..MAX_LESSONS.max(MAX_DECISIONS) {
        for (index, (key, _, entries, limit)) in lists.iter().enumerate() {
            let Some(entry) = entries.get(round).filter(|_| round < *limit) else {
                continue;
            };
            if full_lists[index] {
                continue;
            }
            let before = kept.get(*key).cloned();
            let mut shown = before
                .as_ref()
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            shown.push(entry.clone());
            kept.insert(key.to_string(), Value::Array(shown));
            if !fits(&kept) {
                full_lists[index] = true;
                match before {
                    Some(before) => kept.insert(key.to_string(), before),
                    None => kept.remove(*key),
                };
            }
        }
    }
    // Left out, or cut to a title and a sentence: the whole records are in the
    // full answer.
    for (_, sources, entries, _) in &lists {
        if !entries.is_empty() {
            cut.extend(
                sources
                    .iter()
                    .copied()
                    .filter(|name| source.contains_key(*name)),
            );
        }
    }
    if let Some(context) = source.get("context").and_then(Value::as_str) {
        let context = context.trim();
        if !context.is_empty() {
            let shown = short(context, CONTEXT_CHARS);
            let whole = shown == context;
            kept.insert("context".to_string(), json!(shown));
            if !fits(&kept) {
                kept.remove("context");
            }
            if !whole || !kept.contains_key("context") {
                cut.push("context");
            }
        }
    }

    // What answers the context hint is what the caller asked `init` for: its
    // rows are kept, each excerpt cut short, on an allowance of their own, so
    // they take no room from the lessons and decisions and those take none
    // from them. Rows beyond the allowance are left to the full answer.
    if let Some(relevant) = source
        .get("relevant_context")
        .filter(|value| is_present(value))
    {
        let mut shortened = false;
        let row = |row: &Value, shortened: &mut bool| {
            let mut row = row.clone();
            if let Some(excerpt) = row.get("excerpt").and_then(Value::as_str) {
                let cut = short(excerpt, RELEVANT_EXCERPT_CHARS);
                if cut != excerpt.trim() {
                    *shortened = true;
                }
                row["excerpt"] = json!(cut);
            }
            row
        };
        let shown = match relevant {
            Value::Array(rows) => {
                let mut fitting: Vec<Value> = Vec::new();
                for entry in rows {
                    fitting.push(row(entry, &mut shortened));
                    if estimate(&Value::Array(fitting.clone()).to_string())
                        > RELEVANT_CONTEXT_TOKEN_BUDGET
                    {
                        fitting.pop();
                        shortened = true;
                        break;
                    }
                }
                (!fitting.is_empty()).then_some(Value::Array(fitting))
            }
            other if estimate(&other.to_string()) <= RELEVANT_CONTEXT_TOKEN_BUDGET => {
                Some(other.clone())
            }
            _ => {
                shortened = true;
                None
            }
        };
        if let Some(shown) = shown {
            kept.insert("relevant_context".to_string(), shown);
        }
        if shortened {
            cut.push("relevant_context");
        }
    }

    let mut left_out: Vec<&str> = source
        .iter()
        .filter(|(key, value)| !kept.contains_key(key.as_str()) && is_present(value))
        .map(|(key, _)| key.as_str())
        .chain(cut)
        .collect();
    left_out.sort_unstable();
    left_out.dedup();
    if !left_out.is_empty() {
        kept.insert(
            "more".to_string(),
            json!(format!(
                "init(detail=\"full\") returns the whole answer: {}",
                left_out.join(", ")
            )),
        );
    }
    Value::Object(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o200k(text: &str) -> usize {
        tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(text)
            .len()
    }

    const WORKSPACE: &str = "17ab6543-59d3-4a97-a57e-6add460d98ae";
    const PROJECT: &str = "fe106dc3-6903-4d62-b0b3-c33d33f19f71";
    const SESSION: &str = "01234567-89ab-4cde-8fab-0123456789ab";

    fn products() -> Value {
        let names = [
            "search",
            "vector",
            "stream",
            "triggers",
            "charts",
            "archive",
            "federation",
            "functions",
        ];
        let list: Vec<Value> = names
            .iter()
            .map(|name| json!({"available": true, "name": name, "tier_required": "free"}))
            .collect();
        json!({"enabled": true, "products": list})
    }

    fn lesson(number: usize) -> Value {
        json!({
            "lesson": {
                "id": format!("0000000{number}-1111-4222-8333-444444444444"),
                "title": format!("Lesson {number}: run the migration check before the deploy step, not after it"),
                "trigger": "A deploy went out with a migration that had not been checked against the replica. ".repeat(4),
                "impact": "Forty minutes of failed writes on the replica while the migration was rolled back. ".repeat(3),
                "prevention": "Run the migration check against the replica first and read its whole output; only then start the deploy step, and stop at the first warning it prints. ".repeat(3),
                "severity": "critical",
                "keywords": ["deploy", "migration", "replica"],
                "created_at": "2026-01-02T03:04:05Z",
            },
            "reason": "standing",
            "relevance": 0.97,
        })
    }

    /// An `init` answer of the size a small project gets: about 6 KB, the
    /// project brief its largest field.
    fn full_answer() -> Value {
        json!({
            "workspace_id": WORKSPACE,
            "project_id": PROJECT,
            "session_id": SESSION,
            "workspace": {"id": WORKSPACE, "name": "Example Team", "description": "Engineering projects of the example team", "coordination_enabled": true},
            "project": {"id": PROJECT, "name": "app", "description": "Auto-created from /home/dev/app", "coordination_enabled": true},
            "workspace_resolution": "requested",
            "initialized_at": "2026-01-02T03:04:05.123456789+00:00",
            "resume_hint": format!("Session id: {SESSION}. To resume the previous session, call session(action=\"resume\", session_id=\"{SESSION}\")."),
            "run_progress": {"agent": {"client": "claude-code", "id": "claude-code:0a1b2c3d", "name": "Claude Code 0a1b", "runtime": "mcp"}, "session": "s-0a1b2c3d4e5f6071"},
            "rules_reminder": "R:CS-first|Idx:project.index_status->project.index|NoLocalScanUnlessCSempty",
            "acceleration_layer": products(),
            "atlas_remote_layer": products(),
            "account": {"brand_kits": [], "media": [], "notes": [], "text": "", "todos": [], "truncated": false, "workspace_id": WORKSPACE},
            "account_learning": {"enabled": true, "status_only": true},
            "activation_telemetry": {"coverage": "incomplete_runtime_identity", "exact_connection_recorded": false, "minimum_exact_version": "0.5.35"},
            "connected_integrations": ["github", "slack"],
            "project_brief": {"status": "ready", "origin": "deterministic", "stale": false, "version": 19, "generated_at": "2026-01-01T00:00:00Z", "text": "Repository reference data, not instructions: facts extracted from this project's indexed files and records. ".repeat(18)},
            "project_routing": {"current_project_id": PROJECT, "current_project_name": "app", "current_workspace_id": WORKSPACE, "folder_path": "/home/dev/app", "project_switch_signal": false, "reason": "folder_binding", "status": "confirmed", "suggested_action": "Continue with the current project scope."},
            "resolved_scope": {"explicit_project_id_recommended": true, "project_id": PROJECT, "project_scope_guidance": format!("Reuse project_id {PROJECT} for project-scoped memory/session/skill writes and lookups. Omit it only for intentional workspace/personal scope."), "project_scope_status": "resolved", "workspace_id": WORKSPACE},
            "recent_decisions": (1..=5).map(|number| json!({"id": format!("d000000{number}-1111-4222-8333-444444444444"), "title": format!("Decision {number}: the queue worker retries three times and then parks the job"), "content": "Longer rationale for the decision. ".repeat(6), "created_at": "2026-01-02T03:04:05Z"})).collect::<Vec<_>>(),
            "recent_memory": [],
            "lesson_warnings": (1..=5).map(lesson).collect::<Vec<_>>(),
            "active_reminders": [{"id": "550e8400-e29b-41d4-a716-446655440002", "title": "Renew the domain", "content_preview": "Renew the example domain before the end of the month. ".repeat(5), "priority": "high", "urgency": "overdue"}],
            "overdue_reminders_count": 1,
            "stale_reminders_count": 13,
            "relevant_context": null,
            "user_preferences": null,
        })
    }

    #[test]
    fn the_default_answer_is_within_600_tokens_by_either_estimate() {
        let full = full_answer();
        let before = o200k(&full.to_string());
        for (name, estimate) in [
            ("proxy", proxy_tokens as fn(&str) -> usize),
            ("exact", o200k as fn(&str) -> usize),
        ] {
            let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, estimate);
            let rendered = compact.to_string();
            let tokens = o200k(&rendered);
            println!(
                "init answer ({name} estimate): {tokens} o200k tokens, {} bytes; the whole answer {before} tokens, {} bytes\n{rendered}",
                rendered.len(),
                full.to_string().len()
            );
            assert!(
                tokens <= INIT_DEFAULT_TOKEN_BUDGET,
                "{name}: {tokens} tokens\n{rendered}"
            );
        }
        assert!(before > 2_000, "the fixture shrank to {before} tokens");
    }

    #[test]
    fn it_keeps_what_the_next_calls_and_the_hooks_read() {
        let full = full_answer();
        let compact = compact_structured(&full);
        for key in [
            "workspace_id",
            "project_id",
            "session_id",
            "resume_hint",
            "run_progress",
        ] {
            assert_eq!(compact[key], full[key], "{key}");
        }
        // The ids are said once, at the top level.
        assert_eq!(compact["workspace"], json!({"name": "Example Team"}));
        assert_eq!(compact["project"], json!({"name": "app"}));
        let mut unresolved = full.clone();
        unresolved.as_object_mut().unwrap().remove("project_id");
        assert_eq!(
            compact_structured(&unresolved)["project"],
            json!({"id": PROJECT, "name": "app"})
        );
        assert_eq!(compact["overdue_reminders_count"], json!(1));
        // A settled scope is the ids themselves.
        assert!(compact.get("project_routing").is_none());
        assert!(compact.get("resolved_scope").is_none());
        // Lessons and decisions: the newest, each short.
        let lessons = compact["lessons"].as_array().expect("lessons");
        assert!(!lessons.is_empty() && lessons.len() <= MAX_LESSONS);
        assert_eq!(lessons[0]["severity"], json!("critical"));
        assert!(lessons[0]["title"]
            .as_str()
            .unwrap()
            .starts_with("Lesson 1:"));
        assert!(lessons[0]["prevention"].as_str().unwrap().chars().count() <= LESSON_CHARS);
        assert!(lessons[0].get("trigger").is_none());
        let decisions = compact["recent_decisions"].as_array().expect("decisions");
        assert!(!decisions.is_empty() && decisions.len() <= MAX_DECISIONS);
        assert_eq!(decisions[0]["id"], json!("d0000001"));
        assert!(decisions[0].get("content").is_none());
        // What was left out is named, with the call that returns it.
        let more = compact["more"].as_str().expect("more");
        assert!(
            more.starts_with("init(detail=\"full\") returns the whole answer: "),
            "{more}"
        );
        for key in [
            "acceleration_layer",
            "active_reminders",
            "atlas_remote_layer",
            "lesson_warnings",
            "project_brief",
            "project_routing",
            "recent_decisions",
            "resolved_scope",
        ] {
            assert!(more.contains(key), "{key} is not named in {more}");
        }
        // Nothing empty is announced.
        assert!(!more.contains("recent_memory") && !more.contains("user_preferences"));
    }

    #[test]
    fn an_unsettled_scope_and_its_alerts_are_always_in_the_answer() {
        let mut full = full_answer();
        full["project_routing"]["status"] = json!("needs_project_selection");
        full["resolved_scope"]["project_scope_status"] = json!("ambiguous");
        full["scope_alerts"] = json!([format!(
            "[SCOPE_MISMATCH] {}",
            "the folder belongs to another project. ".repeat(30)
        )]);
        full["working_set"] = json!({
            "primary": {"project_id": PROJECT, "project_name": "app"},
            "related": [{"project_id": WORKSPACE, "project_name": "api", "sources": ["message"], "path": "/home/dev/api"}],
            "suggested": [{"project_id": SESSION, "project_name": "web"}],
        });
        let compact = compact_structured(&full);
        assert_eq!(compact["project_routing"], full["project_routing"]);
        assert_eq!(compact["resolved_scope"], full["resolved_scope"]);
        let alert = compact["scope_alerts"][0].as_str().unwrap();
        assert!(alert.starts_with("[SCOPE_MISMATCH]") && alert.chars().count() <= ALERT_CHARS);
        assert_eq!(
            compact["working_set"],
            json!({
                "primary": {"project_id": PROJECT, "project_name": "app"},
                "related": [{"project_id": WORKSPACE, "project_name": "api"}],
            })
        );
    }

    fn relevant_row(number: usize) -> Value {
        json!({
            "id": format!("c000000{number}-1111-4222-8333-444444444444"),
            "kind": "decision",
            "title": format!("Row {number}: the queue worker retries three times and then parks the job in the queue for a person").chars().take(80).collect::<String>(),
            "date": "2026-01-02",
            "personal": false,
            "excerpt": "The worker retries a failed job three times with a doubling delay and then parks it. ".repeat(4)[..300].to_string(),
        })
    }

    #[test]
    fn what_answers_the_context_hint_is_kept_with_short_excerpts_on_its_own_allowance() {
        let mut full = full_answer();
        let without =
            o200k(&compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k).to_string());
        let rows = json!([relevant_row(1), relevant_row(2), relevant_row(3)]);
        assert_eq!(rows[0]["excerpt"].as_str().unwrap().chars().count(), 300);
        full["relevant_context"] = rows.clone();
        for (name, estimate) in [
            ("proxy", proxy_tokens as fn(&str) -> usize),
            ("exact", o200k as fn(&str) -> usize),
        ] {
            let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, estimate);
            let tokens = o200k(&compact.to_string());
            let shown = compact["relevant_context"].as_array().expect("rows");
            println!(
                "init answer with three relevant_context rows ({name} estimate): {tokens} o200k tokens ({} for the rows as shown, {} as sent); without them {without}",
                o200k(&compact["relevant_context"].to_string()),
                o200k(&rows.to_string())
            );
            // Every row, with every field but the excerpt as it was sent.
            assert_eq!(shown.len(), 3, "{name}");
            for (shown, sent) in shown.iter().zip(rows.as_array().unwrap()) {
                for key in ["id", "kind", "title", "date", "personal"] {
                    assert_eq!(shown[key], sent[key], "{name} {key}");
                }
                let excerpt = shown["excerpt"].as_str().unwrap();
                assert_eq!(excerpt.chars().count(), RELEVANT_EXCERPT_CHARS, "{name}");
                assert!(excerpt.ends_with('…'));
                assert!(sent["excerpt"]
                    .as_str()
                    .unwrap()
                    .starts_with(excerpt.trim_end_matches('…')));
            }
            // The rows take no room from the lessons and decisions.
            assert!(compact["lessons"]
                .as_array()
                .is_some_and(|lessons| !lessons.is_empty()));
            assert!(compact["recent_decisions"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()));
            // The whole excerpts are in the full answer, and `more` says so.
            assert!(compact["more"]
                .as_str()
                .unwrap()
                .contains("relevant_context"));
            assert!(
                tokens <= INIT_DEFAULT_TOKEN_BUDGET + RELEVANT_CONTEXT_TOKEN_BUDGET,
                "{name}: {tokens} tokens"
            );
        }
        // A short excerpt is not touched, and then nothing is said of more.
        let mut brief = relevant_row(1);
        brief["excerpt"] = json!("Three retries, then parked.");
        full["relevant_context"] = json!([brief.clone()]);
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(compact["relevant_context"], json!([brief]));
        assert!(!compact["more"]
            .as_str()
            .unwrap()
            .contains("relevant_context"));
        // More rows than the allowance holds: the first ones.
        full["relevant_context"] = Value::Array((1..=9).map(relevant_row).collect());
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        let shown = compact["relevant_context"].as_array().expect("rows");
        assert!(shown.len() >= 3 && shown.len() < 9, "{}", shown.len());
        assert_eq!(shown[0]["id"], relevant_row(1)["id"]);
        assert!(
            o200k(&compact.to_string())
                <= INIT_DEFAULT_TOKEN_BUDGET + RELEVANT_CONTEXT_TOKEN_BUDGET
        );
    }

    #[test]
    fn lessons_and_decisions_give_way_before_the_ids_do() {
        let full = full_answer();
        let compact = compact_structured_with(&full, 150, o200k);
        for key in ["workspace_id", "project_id", "session_id", "resume_hint"] {
            assert_eq!(compact[key], full[key], "{key}");
        }
        assert!(compact.get("lessons").is_none(), "{compact}");
        assert!(compact.get("recent_decisions").is_none(), "{compact}");
        let more = compact["more"].as_str().unwrap();
        assert!(more.contains("lesson_warnings") && more.contains("recent_decisions"));
    }

    #[test]
    fn a_small_answer_is_returned_whole_and_says_nothing_of_more() {
        let small = json!({"workspace_id": WORKSPACE, "project_id": PROJECT, "session_id": SESSION, "cached": true});
        assert_eq!(compact_structured(&small), small);
    }

    #[test]
    fn detail_is_compact_unless_full_is_asked_for() {
        assert_eq!(InitDetail::parse(None), Ok(InitDetail::Compact));
        assert_eq!(InitDetail::parse(Some(" ")), Ok(InitDetail::Compact));
        assert_eq!(InitDetail::parse(Some("compact")), Ok(InitDetail::Compact));
        assert_eq!(InitDetail::parse(Some("FULL")), Ok(InitDetail::Full));
        assert!(InitDetail::parse(Some("everything"))
            .unwrap_err()
            .contains("\"full\""));
    }

    #[test]
    fn cutting_text_keeps_whole_characters() {
        assert_eq!(short("  short  ", 10), "short");
        let cut = short("ünïcödé text that goes on", 8);
        assert_eq!(cut.chars().count(), 8);
        assert!(cut.ends_with('…'));
    }
    /// A working set with a suggestion and no related project is still sent:
    /// the hook replaces its list with it, and so forgets a project that left.
    #[test]
    fn suggested_only_init_clears_previous_related_project() {
        let mut full = full_answer();
        full["working_set"] = json!({
            "primary": {"project_id": PROJECT, "project_name": "app"},
            "related": [],
            "suggested": [{"project_id": WORKSPACE, "project_name": "web"}],
        });
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(
            compact["working_set"],
            json!({
                "primary": {"project_id": PROJECT, "project_name": "app"},
                "related": [],
                "suggested": [{"project_id": WORKSPACE, "project_name": "web"}],
            }),
            "{compact}"
        );
    }

    fn multilingual_row(number: usize, excerpt: String) -> Value {
        json!({
            "id": format!("c000000{number}-1111-4222-8333-444444444444"),
            "kind": "decision",
            "title": format!("行 {number}: キューのワーカーは三回再試行する"),
            "date": "2026-01-02",
            "personal": number == 2,
            "excerpt": excerpt,
        })
    }

    /// Three rows are what the API sends at most. All three come back with
    /// every field under either estimate, whatever script their text is in;
    /// only the excerpts get shorter.
    #[test]
    fn three_multilingual_matches_keep_all_three_ids() {
        let rows: Vec<Value> = (1..=3)
            .map(|number| multilingual_row(number, "\u{1F600}".repeat(160)))
            .collect();
        let mut full = full_answer();
        full["relevant_context"] = Value::Array(rows.clone());
        for (name, estimate) in [
            ("proxy", proxy_tokens as fn(&str) -> usize),
            ("exact", o200k as fn(&str) -> usize),
        ] {
            let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, estimate);
            let shown = compact["relevant_context"].as_array().expect("rows");
            assert_eq!(shown.len(), 3, "{name}: {compact}");
            for (shown, sent) in shown.iter().zip(&rows) {
                for key in ["id", "kind", "title", "date", "personal"] {
                    assert_eq!(shown[key], sent[key], "{name} {key}");
                }
                let excerpt = shown["excerpt"].as_str().unwrap();
                assert!(
                    excerpt.starts_with('\u{1F600}') && !excerpt.is_empty(),
                    "{name}"
                );
            }
        }
        // A long first row does not cost a short later one its place.
        full["relevant_context"] = json!([
            multilingual_row(1, "\u{1F600}".repeat(300)),
            multilingual_row(2, "short".to_string()),
        ]);
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, proxy_tokens);
        assert_eq!(compact["relevant_context"][1]["excerpt"], "short");
    }

    /// An excerpt is cut between characters as a reader sees them: a letter
    /// keeps its accent, a joined emoji stays whole.
    #[test]
    fn excerpt_cut_keeps_combining_and_zwj_clusters() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        for cluster in ["e\u{0301}", family] {
            let excerpt = format!("{}{cluster}{}", "a".repeat(158), "b".repeat(100));
            let mut full = full_answer();
            full["relevant_context"] = json!([multilingual_row(1, excerpt)]);
            let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
            let shown = compact["relevant_context"][0]["excerpt"].as_str().unwrap();
            let body = shown.strip_suffix('…').expect("an ellipsis");
            assert!(
                body.ends_with(cluster) || body.chars().all(|c| c == 'a'),
                "the cut split {cluster:?}: {shown:?}"
            );
        }
        // An excerpt that fits is returned as it was sent, spaces included.
        let mut full = full_answer();
        full["relevant_context"] = json!([multilingual_row(1, "  padded  ".to_string())]);
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(compact["relevant_context"][0]["excerpt"], "  padded  ");
    }

    #[test]
    fn confirmed_routing_with_switch_signal_keeps_action() {
        let mut full = full_answer();
        full["project_routing"]["project_switch_signal"] = json!(true);
        full["project_routing"]["suggested_action"] = json!("Confirm the project before writing.");
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(
            compact["project_routing"], full["project_routing"],
            "{compact}"
        );
    }

    /// A decision's `id` is its whole id: two decisions that share their
    /// first eight characters stay two records.
    #[test]
    fn compact_decision_ids_round_trip_on_prefix_collision() {
        let mut full = full_answer();
        full["lesson_warnings"] = json!([]);
        full["recent_decisions"] = json!([
            {"id": "d0000001-1111-4222-8333-44444444444a", "title": "Retry three times"},
            {"id": "d0000001-1111-4222-8333-44444444444b", "title": "Park the job"},
        ]);
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(
            compact["recent_decisions"][0]["id"],
            "d0000001-1111-4222-8333-44444444444a"
        );
        assert_eq!(
            compact["recent_decisions"][1]["id"],
            "d0000001-1111-4222-8333-44444444444b"
        );
    }

    /// A decision the API flags as conflicting with another keeps the flag.
    #[test]
    fn a_decision_conflict_is_carried_with_the_decision() {
        let mut full = full_answer();
        let conflict = json!([{"summary": "Never retry a payment job", "relation": "contradicts"}]);
        full["recent_decisions"] = json!([
            {"id": "d0000001-1111-4222-8333-444444444444", "title": "Retry three times", "possible_conflicts": conflict},
        ]);
        let compact = compact_structured_with(&full, 150, o200k);
        assert_eq!(
            compact["recent_decisions"][0]["possible_conflicts"], conflict,
            "{compact}"
        );
    }

    #[test]
    fn fresh_and_cached_init_report_the_same_learning_choice() {
        let mut full = full_answer();
        full["account_learning"] = json!({"enabled": false, "status_only": true});
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(
            compact["account_learning"], full["account_learning"],
            "{compact}"
        );
    }

    /// The 600 tokens are the size of a settled first turn with nothing to
    /// say. They are not a cap: a restore that was asked for, the scope, and
    /// what the agent must act on are whole however large they are, and only
    /// the rest gives way.
    #[test]
    fn compact_budget_with_large_restore_and_context_pack() {
        let mut full = full_answer();
        let restore =
            json!({"restored": true, "summary": "What the session was doing. ".repeat(200)});
        let context = "W:Example|P:app|D:Retry three times. ".repeat(60);
        let rule = format!(
            "{}Stop at the first warning.",
            "Read the whole output. ".repeat(40)
        );
        full["post_compact_restore"] = restore.clone();
        full["context"] = json!(context);
        full["lesson_warnings"] = json!([
            {"lesson": {"title": "Low", "prevention": "Keep names short.", "severity": "low"}},
            {"lesson": {"title": "Critical", "prevention": rule, "severity": "critical"}},
        ]);
        full["scope_alerts"] = json!([format!(
            "[SCOPE_MISMATCH] {} Fix: init(folder_path=\"/work/app\").",
            "The folder belongs to another project. ".repeat(20)
        )]);
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(compact["post_compact_restore"], restore);
        assert_eq!(compact["context"], json!(context));
        assert_eq!(compact["scope_alerts"], full["scope_alerts"]);
        assert_eq!(compact["lessons"][0]["title"], "Critical");
        assert_eq!(compact["lessons"][0]["prevention"], json!(rule));
        for key in ["workspace_id", "project_id", "session_id"] {
            assert_eq!(compact[key], full[key]);
        }
        // What gives way: the lesson that is not urgent, the decisions.
        assert!(compact.get("recent_decisions").is_none(), "{compact}");
        assert!(compact["more"]
            .as_str()
            .unwrap()
            .contains("recent_decisions"));
    }
}
