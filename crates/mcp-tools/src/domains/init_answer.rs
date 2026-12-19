//! What `init` answers by default.
//!
//! An `init` answer stays in the conversation for every later model call, so
//! by default it is not everything the API sent. It is, in this order:
//!
//! 1. the ids and the scope: `workspace_id`, `project_id` and `session_id` at
//!    the top level, and anything about a scope that is not settled;
//! 2. what the rules tell an agent to act on at the first turn: preferences,
//!    matched skills, the context pack, every critical or high lesson with
//!    its whole prevention, a decision the API flags as conflicting;
//! 3. what the caller asked for: the rows that answer `context_hint`
//!    (`relevant_context`), and recent memory or decisions when the call
//!    named them;
//! 4. the rest that is cheap and useful: the other lessons and the newest
//!    decisions, each short, while the answer stays within
//!    [`INIT_DEFAULT_TOKEN_BUDGET`].
//!
//! That budget is the size of a settled first turn with nothing to say. It is
//! not a cap: nothing in 1 to 3 is dropped or cut to meet it. Everything else
//! (the ready project brief, the account's products, reminders, whole lesson
//! and decision records, integrations) is in the full answer:
//! `init(detail="full")` initializes again and returns it as `init` gave it
//! before this module existed, its text followed by the same lists the
//! default text has, whole ([`full_text_sections`]). Nothing of an answer is
//! kept between calls.
//!
//! The default answer is one value with two renderings. The structured
//! content is the value; the text is the handler's notes followed by
//! [`text_sections`] of the same value, so a client that shows only one of
//! the two is told the same. The value's `notices` are the notes of the text
//! that no other field carries.

use serde_json::{json, Map, Value};
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;

/// Tokens of a default answer for a settled first turn with nothing to say,
/// and the room the lessons and decisions of step 4 are added within.
pub(crate) const INIT_DEFAULT_TOKEN_BUDGET: usize = 600;

/// Lessons that are not critical or high, at most.
const MAX_OTHER_LESSONS: usize = 3;
/// Decisions without a conflict flag, at most.
const MAX_DECISIONS: usize = 3;
const TITLE_CHARS: usize = 120;
/// Characters of the prevention of a lesson that is not critical or high.
const LESSON_CHARS: usize = 240;
/// Tokens the `relevant_context` rows aim for: the API sends up to three rows
/// with excerpts of up to 300 characters (about 370 tokens). Every row and
/// every field is kept; each excerpt is cut to 160 characters (about 290
/// tokens for three rows), and further down [`RELEVANT_EXCERPT_STEPS`] only
/// while the rows are over this figure, so the rows are never fewer than the
/// API sent.
pub(crate) const RELEVANT_CONTEXT_TOKEN_BUDGET: usize = 400;
/// Lengths an excerpt is cut to, in characters as a reader sees them.
const RELEVANT_EXCERPT_STEPS: [usize; 5] = [160, 120, 80, 60, 40];
/// Room kept for the `more` line, which names the fields left out.
const MORE_LINE_TOKENS: usize = 100;
/// How the `more` line starts: what `init(detail="full")` does. It is a new
/// initialization, so what the first call was given has to be given again.
pub(crate) const MORE_LINE_LEAD: &str = "init(detail=\"full\") initializes again and returns everything; pass context_hint and include_* again for the same grounding, and folder_path or the ids too on a connection without a session. Left out or shortened: ";

/// How much of its answer an `init` call asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitDetail {
    /// The default: see the module's list.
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

/// What the call named, beyond the defaults: a field asked for by name is
/// returned as the API sent it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct InitAsk {
    /// `include_recent_memory=true` was passed.
    pub recent_memory: bool,
    /// `include_decisions=true` was passed.
    pub decisions: bool,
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

/// `text` cut to `max` characters as a reader sees them (a letter with its
/// accent, a joined emoji), the last of them an ellipsis; `None` when it
/// already fits, and is then to be used as it is.
fn cut_graphemes(text: &str, max: usize) -> Option<String> {
    let mut graphemes = text.grapheme_indices(true);
    let (end, _) = graphemes.nth(max)?;
    let keep = text
        .grapheme_indices(true)
        .nth(max.saturating_sub(1))
        .map_or(end, |(start, _)| start);
    Some(format!("{}…", &text[..keep]))
}

/// `text` cut to `max` characters, as [`cut_graphemes`] cuts.
fn short(text: &str, max: usize) -> String {
    let text = text.trim();
    cut_graphemes(text, max).unwrap_or_else(|| text.to_string())
}

/// The whole sentences of `text` that fit `max` characters; the first
/// sentence alone, cut, when even that is longer.
fn short_sentences(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.graphemes(true).count() <= max {
        return text.to_string();
    }
    let mut end = 0;
    for (index, sentence) in text.split_sentence_bound_indices() {
        let next = index + sentence.len();
        if text[..next].trim_end().graphemes(true).count() > max {
            break;
        }
        end = next;
    }
    match text[..end].trim_end() {
        "" => short(text, max),
        whole => format!("{whole} …"),
    }
}

fn text_of<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The id and the name of a workspace or project record.
fn id_and_name(record: &Value) -> Option<Value> {
    let mut kept = Map::new();
    for key in ["id", "name"] {
        if let Some(value) = record.get(key).filter(|value| !value.is_null()) {
            kept.insert(key.to_string(), value.clone());
        }
    }
    (!kept.is_empty()).then_some(Value::Object(kept))
}

/// The working set as the hooks and an agent read it: the id and name of the
/// primary project, of each related one and of each suggested one. A view
/// with a suggestion and no related project is a view too: the hook replaces
/// its list with it, and so forgets a project that left the set. A view with
/// neither is its empty `related` list alone.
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
    let list = |key: &str| -> Vec<Value> {
        view.get(key)
            .and_then(Value::as_array)
            .map(|entries| entries.iter().map(entry).collect())
            .unwrap_or_default()
    };
    let (related, suggested) = (list("related"), list("suggested"));
    if related.is_empty() && suggested.is_empty() {
        // The API sent a working set with no related project: the list is
        // kept, empty, so a reader forgets a project that left the set.
        return view
            .get("related")
            .is_some_and(Value::is_array)
            .then(|| json!({"related": []}));
    }
    let mut kept = Map::new();
    kept.insert(
        "primary".to_string(),
        view.get("primary").map(entry).unwrap_or(Value::Null),
    );
    kept.insert("related".to_string(), Value::Array(related));
    if !suggested.is_empty() {
        kept.insert("suggested".to_string(), Value::Array(suggested));
    }
    Some(Value::Object(kept))
}

/// 0 for critical, 1 for high: the lessons whose prevention is never cut.
fn severity_rank(lesson: &Value) -> usize {
    match text_of(lesson, &["severity"])
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "critical" => 0,
        "high" => 1,
        "medium" => 2,
        "low" => 3,
        _ => 4,
    }
}

/// The id a lesson record carries, if any.
fn lesson_id(lesson: &Value) -> Option<&str> {
    text_of(lesson, &["id"])
}

/// How much of a lesson a record holds: the length of its prevention.
fn lesson_completeness(lesson: &Value) -> usize {
    text_of(lesson, &["prevention"]).map_or(0, str::len)
}

/// One lesson made of two records with the same id: the more complete
/// record (the longer prevention), with the more severe of the two
/// severities and, when it has no title, the other record's title. The API
/// can send a short preview with a warning and the whole record among the
/// high-priority lessons, each with or without a severity.
fn merged_lesson(kept: &Value, other: &Value) -> Value {
    let (complete, preview) = if lesson_completeness(other) > lesson_completeness(kept) {
        (other, kept)
    } else {
        (kept, other)
    };
    let mut merged = complete.clone();
    if let Some(fields) = merged.as_object_mut() {
        if severity_rank(preview) < severity_rank(complete) {
            if let Some(severity) = preview.get("severity") {
                fields.insert("severity".to_string(), severity.clone());
            }
        }
        if text_of(complete, &["title"]).is_none() {
            if let Some(title) = text_of(preview, &["title"]) {
                fields.insert("title".to_string(), json!(title));
            }
        }
    }
    merged
}

/// The lessons of an answer, most severe first, each once. The API sends
/// them as `lesson_warnings[].lesson` and as `high_priority_lessons[]`.
///
/// They are sorted before duplicates are dropped, and a duplicate is a record
/// with the same id, never one with the same title: two lessons can share a
/// title and ask for different things. Two records with one id are one
/// lesson ([`merged_lesson`]): the more complete text with the more severe
/// severity. A record with a prevention and no title is a lesson too, and a
/// `high_priority_lessons` record that names no severity is a high one.
fn lessons_of(source: &Map<String, Value>) -> Vec<Cow<'_, Value>> {
    let mut records: Vec<Cow<'_, Value>> = ["lesson_warnings", "high_priority_lessons"]
        .iter()
        .filter_map(|key| Some((*key, source.get(*key).and_then(Value::as_array)?)))
        .flat_map(|(key, records)| records.iter().map(move |record| (key, record)))
        .map(|(key, record)| (key, record.get("lesson").unwrap_or(record)))
        .filter(|(_, lesson)| text_of(lesson, &["title", "prevention"]).is_some())
        .map(|(key, lesson)| {
            // A record the API lists as high priority and gives no severity
            // is a high lesson.
            if key == "high_priority_lessons" && text_of(lesson, &["severity"]).is_none() {
                let mut high = lesson.clone();
                if let Some(fields) = high.as_object_mut() {
                    fields.insert("severity".to_string(), json!("high"));
                }
                Cow::Owned(high)
            } else {
                Cow::Borrowed(lesson)
            }
        })
        .collect();
    records.sort_by_key(|lesson| severity_rank(lesson));
    let mut lessons: Vec<Cow<'_, Value>> = Vec::with_capacity(records.len());
    let mut place_of: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for lesson in records {
        match lesson_id(&lesson).map(|id| (id.to_string(), place_of.get(id).copied())) {
            Some((_, Some(place))) => {
                lessons[place] = Cow::Owned(merged_lesson(&lessons[place], &lesson));
            }
            Some((id, None)) => {
                place_of.insert(id, lessons.len());
                lessons.push(lesson);
            }
            None => lessons.push(lesson),
        }
    }
    // A merged record that took the place of a more severe one keeps the
    // order true.
    lessons.sort_by_key(|lesson| severity_rank(lesson));
    lessons
}

/// A lesson as one record: its title, its prevention and its severity. The
/// prevention of a critical or high lesson is whole; another one's is the
/// sentences that fit [`LESSON_CHARS`].
fn lesson_entry(lesson: &Value) -> Value {
    lesson_record(lesson, severity_rank(lesson) <= 1)
}

/// [`lesson_entry`] with its title and prevention `whole`, or shortened.
fn lesson_record(lesson: &Value, whole: bool) -> Value {
    let mut entry = Map::new();
    if let Some(title) = text_of(lesson, &["title"]) {
        let title = if whole {
            title.to_string()
        } else {
            short(title, TITLE_CHARS)
        };
        entry.insert("title".to_string(), json!(title));
    }
    if let Some(prevention) = text_of(lesson, &["prevention"]) {
        let prevention = if whole {
            prevention.to_string()
        } else {
            short_sentences(prevention, LESSON_CHARS)
        };
        entry.insert("prevention".to_string(), json!(prevention));
    }
    if let Some(severity) = text_of(lesson, &["severity"]) {
        entry.insert("severity".to_string(), json!(severity));
    }
    Value::Object(entry)
}

/// What the API flagged a decision as conflicting with, if anything.
fn conflicts_of(decision: &Value) -> Option<&Value> {
    decision
        .get("possible_conflicts")
        .or_else(|| {
            decision
                .get("metadata")
                .and_then(|metadata| metadata.get("possible_conflicts"))
        })
        .filter(|conflicts| is_present(conflicts))
}

/// A decision as its whole id, its title and its conflict flag.
fn decision_entry(record: &Value) -> Option<Value> {
    let title = text_of(record, &["title", "summary"])?;
    let mut entry = Map::new();
    if let Some(id) = record.get("id").filter(|id| !id.is_null()) {
        entry.insert("id".to_string(), id.clone());
    }
    entry.insert("title".to_string(), json!(short(title, TITLE_CHARS)));
    if let Some(conflicts) = conflicts_of(record) {
        entry.insert("possible_conflicts".to_string(), conflicts.clone());
    }
    Some(Value::Object(entry))
}

/// The rows that answer the context hint: every row and every field, each
/// excerpt cut to `chars`. The flag says whether an excerpt was cut.
fn relevant_rows(rows: &[Value], chars: usize) -> (Vec<Value>, bool) {
    let mut shortened = false;
    let rows = rows
        .iter()
        .map(|row| {
            let mut row = row.clone();
            let cut = row
                .get("excerpt")
                .and_then(Value::as_str)
                .and_then(|excerpt| cut_graphemes(excerpt, chars));
            if let Some(cut) = cut {
                row["excerpt"] = json!(cut);
                shortened = true;
            }
            row
        })
        .collect();
    (rows, shortened)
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
pub(crate) fn compact_structured(full: &Value, ask: InitAsk) -> Value {
    compact_structured_asked(full, ask, INIT_DEFAULT_TOKEN_BUDGET, estimated_tokens)
}

/// [`compact_structured_asked`] for a call that named nothing.
#[cfg(test)]
pub(crate) fn compact_structured_with(
    full: &Value,
    budget: usize,
    estimate: fn(&str) -> usize,
) -> Value {
    compact_structured_asked(full, InitAsk::default(), budget, estimate)
}

/// [`compact_structured`] with the budget and the token estimate given. See
/// the module's list for what is kept whole and what is added within
/// `budget`. `more` names every field of `full` that was left out or cut.
pub(crate) fn compact_structured_asked(
    full: &Value,
    ask: InitAsk,
    budget: usize,
    estimate: fn(&str) -> usize,
) -> Value {
    let Some(source) = full.as_object() else {
        return full.clone();
    };
    let mut kept = Map::new();
    let mut cut: Vec<&str> = Vec::new();

    // 1. The ids and the scope, as they are.
    for key in [
        "workspace_id",
        "project_id",
        "session_id",
        "folder_path",
        "cached",
        "resume_hint",
        "run_progress",
        "grounding_handle",
        "version_notice",
        "rules_notice",
        "post_compact_restore",
        "post_compact_restore_error",
        // What init found wrong with the scope it was given, and what it did.
        "scope_resolution",
        "scope_repairs",
        // The scope an answer is for when it is not the session's (the
        // session keeps its own; see `session`).
        "answered_scope",
        "repository_url_ignored",
        // Why the API created no project for the folder (the account keeps
        // ContextStream to its own projects): its reason, for a caller that
        // reads the structured answer.
        crate::domains::session::PROJECT_NOT_CREATED_FIELD,
        "project_relations",
        "scope_alerts",
        // Whether search can be relied on for this checkout.
        "canonical_index_ready",
        "checkout_scope_confirmed",
        "indexing_status",
        // The person's choice about account learning, as a repeated init
        // reports it.
        "account_learning",
        // 2. What the agent acts on at the first turn.
        "user_preferences",
        "matched_skills",
        "matched_skills_typed",
        "instructions",
        "remember_items",
        "context",
        // The notes of the text that no other field carries.
        "notices",
        // The names, where the API sends them beside the records.
        "workspace_name",
        "project_name",
    ] {
        if let Some(value) = source.get(key).filter(|value| is_present(value)) {
            kept.insert(key.to_string(), value.clone());
        }
    }
    // A grounding handle the API nests under `data` is the same handle.
    if !kept.contains_key("grounding_handle") {
        if let Some(handle) = source
            .get("data")
            .and_then(|data| data.get("grounding_handle"))
            .filter(|handle| is_present(handle))
        {
            kept.insert("grounding_handle".to_string(), handle.clone());
        }
    }
    for key in ["workspace", "project"] {
        if let Some(record) = source.get(key).and_then(id_and_name) {
            // Its other fields are in the full answer, and `more` says so.
            if source.get(key) != Some(&record) {
                cut.push(key);
            }
            kept.insert(key.to_string(), record);
        }
    }
    // A scope that resolved cleanly says nothing the ids do not, unless it
    // signals a switch of project, which comes with an action.
    if let Some(routing) = source
        .get("project_routing")
        .filter(|value| is_present(value))
    {
        let settled = routing.get("status").and_then(Value::as_str) == Some("confirmed")
            && routing
                .get("project_switch_signal")
                .and_then(Value::as_bool)
                != Some(true);
        if !settled {
            kept.insert("project_routing".to_string(), routing.clone());
        }
    }
    if let Some(scope) = source
        .get("resolved_scope")
        .filter(|value| is_present(value))
    {
        if scope.get("project_scope_status").and_then(Value::as_str) != Some("resolved") {
            kept.insert("resolved_scope".to_string(), scope.clone());
        }
    }
    // A brief that is ready is reference data; one that is missing asks this
    // session to write it.
    if let Some(brief) = source
        .get("project_brief")
        .filter(|value| is_present(value))
    {
        if brief.get("status").and_then(Value::as_str) != Some("ready") {
            kept.insert("project_brief".to_string(), brief.clone());
        }
    }
    if let Some(view) = source.get("working_set") {
        if let Some(ids) = working_set_ids(view) {
            if ids != *view {
                cut.push("working_set");
            }
            kept.insert("working_set".to_string(), ids);
        }
    }
    if let Some(count) = source
        .get("overdue_reminders_count")
        .and_then(Value::as_u64)
        .filter(|count| *count > 0)
    {
        kept.insert("overdue_reminders_count".to_string(), json!(count));
    }

    // 2, continued: every critical or high lesson, whole, and every decision
    // that is flagged as conflicting.
    let lessons = lessons_of(source);
    let urgent = lessons
        .iter()
        .take_while(|lesson| severity_rank(lesson) <= 1)
        .count();
    let mut shown_lessons: Vec<Value> = lessons[..urgent]
        .iter()
        .map(|lesson| lesson_entry(lesson))
        .collect();
    let decisions: Vec<&Value> = source
        .get("recent_decisions")
        .and_then(Value::as_array)
        .map(|records| records.iter().collect())
        .unwrap_or_default();
    let mut shown_decisions: Vec<Value> = if ask.decisions {
        decisions.iter().map(|record| (*record).clone()).collect()
    } else {
        decisions
            .iter()
            .filter(|record| conflicts_of(record).is_some())
            .filter_map(|record| decision_entry(record))
            .collect()
    };

    // 3. What the caller asked for, as the API sent it: a list that was
    // asked for and is empty is in the answer, empty.
    if ask.recent_memory {
        if let Some(memory) = source.get("recent_memory").filter(|value| !value.is_null()) {
            kept.insert("recent_memory".to_string(), memory.clone());
        }
    }
    if let Some(relevant) = source
        .get("relevant_context")
        .filter(|value| is_present(value))
    {
        match relevant.as_array() {
            Some(rows) => {
                let mut shown = (rows.clone(), false);
                for chars in RELEVANT_EXCERPT_STEPS {
                    shown = relevant_rows(rows, chars);
                    if estimate(&Value::Array(shown.0.clone()).to_string())
                        <= RELEVANT_CONTEXT_TOKEN_BUDGET
                    {
                        break;
                    }
                }
                if shown.1 {
                    cut.push("relevant_context");
                }
                kept.insert("relevant_context".to_string(), Value::Array(shown.0));
            }
            None => {
                kept.insert("relevant_context".to_string(), relevant.clone());
            }
        }
    }

    // 4. The other lessons and the newest decisions, while they fit: a
    // lesson, then a decision, then the next lesson, so neither list takes
    // the room of the other. A list stops at its first entry that does not
    // fit. The closing `more` line is written last, so its room is set aside.
    let asked_decisions = ask.decisions
        && source
            .get("recent_decisions")
            .is_some_and(|value| !value.is_null());
    let place = |kept: &mut Map<String, Value>, lessons: &[Value], decisions: &[Value]| {
        for (key, list, asked) in [
            ("lessons", lessons, false),
            ("recent_decisions", decisions, asked_decisions),
        ] {
            if list.is_empty() && !asked {
                kept.remove(key);
            } else {
                kept.insert(key.to_string(), Value::Array(list.to_vec()));
            }
        }
    };
    place(&mut kept, &shown_lessons, &shown_decisions);
    let fits = |kept: &Map<String, Value>| {
        estimate(&Value::Object(kept.clone()).to_string()) + MORE_LINE_TOKENS <= budget
    };
    let other_lessons: Vec<Value> = lessons[urgent..]
        .iter()
        .take(MAX_OTHER_LESSONS)
        .map(|lesson| lesson_entry(lesson))
        .collect();
    let other_decisions: Vec<Value> = if ask.decisions {
        Vec::new()
    } else {
        decisions
            .iter()
            .filter(|record| conflicts_of(record).is_none())
            .take(MAX_DECISIONS)
            .filter_map(|record| decision_entry(record))
            .collect()
    };
    let (mut lessons_open, mut decisions_open) = (true, true);
    for round in 0..MAX_OTHER_LESSONS.max(MAX_DECISIONS) {
        if let Some(entry) = other_lessons.get(round).filter(|_| lessons_open) {
            shown_lessons.push(entry.clone());
            place(&mut kept, &shown_lessons, &shown_decisions);
            if !fits(&kept) {
                shown_lessons.pop();
                lessons_open = false;
            }
        }
        if let Some(entry) = other_decisions.get(round).filter(|_| decisions_open) {
            shown_decisions.push(entry.clone());
            place(&mut kept, &shown_lessons, &shown_decisions);
            if !fits(&kept) {
                shown_decisions.pop();
                decisions_open = false;
            }
        }
    }
    place(&mut kept, &shown_lessons, &shown_decisions);
    // Lesson and decision records are abridged even when all of them are
    // shown: the whole records are in the full answer.
    if !lessons.is_empty() {
        cut.extend(
            ["lesson_warnings", "high_priority_lessons"]
                .into_iter()
                .filter(|name| source.get(*name).is_some_and(is_present)),
        );
    }
    if !decisions.is_empty() && !ask.decisions {
        cut.push("recent_decisions");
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
            json!(format!("{MORE_LINE_LEAD}{}", left_out.join(", "))),
        );
    }
    Value::Object(kept)
}

/// Put the ids `init` resolved at the top level of `answer`, whatever the API
/// echoed there: the hooks and the next calls read them from there. The
/// handler resolves them once (`effective_scope_ids` in `session`), for the
/// session, the text and this answer alike.
pub(crate) fn with_resolved_ids(
    answer: &mut Value,
    workspace_id: Option<String>,
    project_id: Option<String>,
    session_id: Option<String>,
) {
    let Some(fields) = answer.as_object_mut() else {
        return;
    };
    for (key, id) in [("workspace_id", workspace_id), ("project_id", project_id)] {
        if let Some(id) = id {
            fields.insert(key.to_string(), Value::String(id));
        }
    }
    if let Some(id) = session_id {
        if !fields.get("session_id").is_some_and(is_present) {
            fields.insert("session_id".to_string(), Value::String(id));
        }
    }
}

/// A value inside a line of text: a string as it is, anything else as JSON.
fn plain_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_string(),
        other => other.to_string(),
    }
}

/// One entry of a list as a line of text. A string is the line. A record is
/// `<id> [<kind>] <title>: <body>`, each part only when the record has it,
/// followed by its other fields as `key: value`; nothing of it is left out.
fn item_text(item: &Value) -> String {
    let Some(fields) = item.as_object() else {
        return plain_text(item);
    };
    const ID: [&str; 1] = ["id"];
    const KIND: [&str; 3] = ["kind", "event_type", "type"];
    const TITLE: [&str; 3] = ["title", "name", "key"];
    const BODY: [&str; 5] = ["excerpt", "content", "value", "summary", "prevention"];
    let mut used: Vec<&str> = Vec::new();
    let mut part = |keys: &[&'static str]| {
        let key = keys
            .iter()
            .find(|key| fields.get(**key).is_some_and(is_present))?;
        used.push(*key);
        Some(plain_text(&fields[*key]))
    };
    let (id, kind, title, body) = (part(&ID), part(&KIND), part(&TITLE), part(&BODY));
    let mut line = String::new();
    if let Some(id) = id {
        line.push_str(&id);
    }
    if let Some(kind) = kind {
        line.push_str(&format!(" [{kind}]"));
    }
    match (title, body) {
        (Some(title), Some(body)) => line.push_str(&format!(" {title}: {body}")),
        (Some(only), None) | (None, Some(only)) => line.push_str(&format!(" {only}")),
        (None, None) => {}
    }
    for (key, value) in fields {
        if !used.contains(&key.as_str()) && is_present(value) {
            line.push_str(&format!("; {key}: {}", plain_text(value)));
        }
    }
    line.trim_start_matches([' ', ';']).to_string()
}

/// `value` as a titled list, one entry a line; nothing for nothing.
fn list_section(out: &mut String, title: &str, value: Option<&Value>) {
    let Some(value) = value.filter(|value| is_present(value)) else {
        return;
    };
    out.push_str(&format!("\n\n{title}"));
    match value.as_array() {
        Some(items) => {
            for item in items {
                out.push_str(&format!("\n- {}", item_text(item)));
            }
        }
        None => out.push_str(&format!("\n- {}", item_text(value))),
    }
}

/// The text rendering of a default answer: what its structured content says
/// and the handler's notes do not. The handler's text already holds the ids,
/// the scope notes and alerts, the context pack, a restore and the `notices`;
/// this adds the preferences, the skills, the lessons (each prevention as it
/// is in `lean`), the decisions, the memory that was asked for, the rows that
/// answer the context hint and the `more` line, so that a client that shows
/// only the text is told what one that shows only the structured content is.
pub(crate) fn text_sections(lean: &Value) -> String {
    let mut out = String::new();
    list_section(
        &mut out,
        "Preferences (follow them):",
        lean.get("user_preferences"),
    );
    list_section(&mut out, "Skills to run now:", lean.get("matched_skills"));
    list_section(
        &mut out,
        "Skills to run now (typed):",
        lean.get("matched_skills_typed"),
    );
    list_section(&mut out, "Instructions:", lean.get("instructions"));
    list_section(&mut out, "Remember:", lean.get("remember_items"));
    if let Some(lessons) = lean.get("lessons").and_then(Value::as_array) {
        if !lessons.is_empty() {
            out.push_str("\n\nLessons (apply them before acting):");
        }
        for lesson in lessons {
            let severity = text_of(lesson, &["severity"])
                .map(|severity| format!("[{severity}] "))
                .unwrap_or_default();
            let line = match (
                text_of(lesson, &["title"]),
                text_of(lesson, &["prevention"]),
            ) {
                (Some(title), Some(prevention)) => format!("{title}: {prevention}"),
                (Some(only), None) | (None, Some(only)) => only.to_string(),
                (None, None) => continue,
            };
            out.push_str(&format!("\n- {severity}{line}"));
        }
    }
    if let Some(decisions) = lean.get("recent_decisions").and_then(Value::as_array) {
        out.push_str(if decisions.is_empty() {
            "\n\nRecent decisions: none."
        } else {
            "\n\nRecent decisions:"
        });
        for decision in decisions {
            let id = decision
                .get("id")
                .filter(|id| is_present(id))
                .map(|id| format!("{} ", item_text(id)))
                .unwrap_or_default();
            let title = text_of(decision, &["title", "summary"]).unwrap_or_default();
            let mut line = format!("\n- {id}{title}");
            if let Some(conflicts) = conflicts_of(decision) {
                let with: Vec<String> = match conflicts.as_array() {
                    Some(items) => items.iter().map(item_text).collect(),
                    None => vec![item_text(conflicts)],
                };
                line.push_str(&format!(" (possible conflict with: {})", with.join(" | ")));
            }
            // A whole record was asked for: its other fields follow.
            if let Some(fields) = decision.as_object() {
                let rest: Map<String, Value> = fields
                    .iter()
                    .filter(|(key, _)| {
                        !["id", "title", "summary", "possible_conflicts"].contains(&key.as_str())
                    })
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                if !rest.is_empty() {
                    line.push_str(&format!("; {}", item_text(&Value::Object(rest))));
                }
            }
            out.push_str(&line);
        }
    }
    if let Some(memory) = lean.get("recent_memory") {
        if memory.as_array().is_some_and(Vec::is_empty) {
            out.push_str("\n\nRecent memory: none.");
        } else {
            list_section(&mut out, "Recent memory:", Some(memory));
        }
    }
    if let Some(relevant) = lean.get("relevant_context").filter(|rows| is_present(rows)) {
        out.push_str("\n\nRelevant to the context hint:");
        match relevant.as_array() {
            Some(rows) => {
                for row in rows {
                    out.push_str(&format!("\n- {}", item_text(row)));
                }
            }
            None => out.push_str(&format!("\n- {}", item_text(relevant))),
        }
    }
    for (title, key) in [
        ("Rules notice:", "rules_notice"),
        ("Overdue reminders:", "overdue_reminders_count"),
    ] {
        list_section(&mut out, title, lean.get(key));
    }
    if let Some(more) = text_of(lean, &["more"]) {
        out.push_str(&format!("\n\n{more}"));
    }
    out
}

/// The text rendering of a full answer, for `init(detail="full")`: the
/// lists [`text_sections`] renders for the default answer, each whole. Every
/// lesson (each once, as [`lessons_of`] merges them) with its whole
/// prevention, every decision as the API sent it, the recent memory and the
/// rows that answer the context hint as sent. It holds every entry the
/// default text holds, and no `more` line, since nothing is left out.
pub(crate) fn full_text_sections(full: &Value) -> String {
    let Some(source) = full.as_object() else {
        return String::new();
    };
    let mut view = Map::new();
    for key in [
        "user_preferences",
        "matched_skills",
        "matched_skills_typed",
        "instructions",
        "remember_items",
        "relevant_context",
        "rules_notice",
    ] {
        if let Some(value) = source.get(key).filter(|value| is_present(value)) {
            view.insert(key.to_string(), value.clone());
        }
    }
    let lessons: Vec<Value> = lessons_of(source)
        .iter()
        .map(|lesson| lesson_record(lesson, true))
        .collect();
    if !lessons.is_empty() {
        view.insert("lessons".to_string(), Value::Array(lessons));
    }
    for key in ["recent_decisions", "recent_memory"] {
        if let Some(list) = source.get(key).filter(|value| value.is_array()) {
            view.insert(key.to_string(), list.clone());
        }
    }
    if let Some(count) = source
        .get("overdue_reminders_count")
        .and_then(Value::as_u64)
        .filter(|count| *count > 0)
    {
        view.insert("overdue_reminders_count".to_string(), json!(count));
    }
    text_sections(&Value::Object(view))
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
                "prevention": if number == 1 {
                    "Run the migration check against the replica first; only then start the deploy step.".to_string()
                } else {
                    "Run the migration check against the replica first and read its whole output. Only then start the deploy step, and stop at the first warning it prints. ".repeat(3)
                },
                "severity": if number == 1 { "critical" } else { "medium" },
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
            "project": {"id": PROJECT, "name": "app", "description": "Auto-created from /workspace/app", "coordination_enabled": true},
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
            "project_routing": {"current_project_id": PROJECT, "current_project_name": "app", "current_workspace_id": WORKSPACE, "folder_path": "/workspace/app", "project_switch_signal": false, "reason": "folder_binding", "status": "confirmed", "suggested_action": "Continue with the current project scope."},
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
        let compact = compact_structured(&full, InitAsk::default());
        for key in [
            "workspace_id",
            "project_id",
            "session_id",
            "resume_hint",
            "run_progress",
        ] {
            assert_eq!(compact[key], full[key], "{key}");
        }
        // A reader of the nested records still finds the id and the name.
        assert_eq!(
            compact["workspace"],
            json!({"id": WORKSPACE, "name": "Example Team"})
        );
        assert_eq!(compact["project"], json!({"id": PROJECT, "name": "app"}));
        assert_eq!(compact["overdue_reminders_count"], json!(1));
        // A settled scope is the ids themselves.
        assert!(compact.get("project_routing").is_none());
        assert!(compact.get("resolved_scope").is_none());
        // Lessons, most severe first, and the newest decisions, each short.
        let lessons = compact["lessons"].as_array().expect("lessons");
        assert!(!lessons.is_empty() && lessons.len() <= 1 + MAX_OTHER_LESSONS);
        assert_eq!(lessons[0]["severity"], json!("critical"));
        for lesson in &lessons[1..] {
            let prevention = lesson["prevention"].as_str().unwrap();
            // Whole sentences only.
            assert!(
                prevention.chars().count() <= LESSON_CHARS + 2,
                "{prevention}"
            );
            assert!(prevention.ends_with(". …"), "{prevention}");
        }
        assert!(lessons[0]["title"]
            .as_str()
            .unwrap()
            .starts_with("Lesson 1:"));
        assert!(lessons[0].get("trigger").is_none());
        let decisions = compact["recent_decisions"].as_array().expect("decisions");
        assert!(!decisions.is_empty() && decisions.len() <= MAX_DECISIONS);
        assert_eq!(decisions[0]["id"], full["recent_decisions"][0]["id"]);
        assert!(decisions[0].get("content").is_none());
        // What was left out is named, with the call that returns it.
        let more = compact["more"].as_str().expect("more");
        assert!(more.starts_with(MORE_LINE_LEAD), "{more}");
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
            "related": [{"project_id": WORKSPACE, "project_name": "api", "sources": ["message"], "path": "/workspace/api"}],
            "suggested": [{"project_id": SESSION, "project_name": "web"}],
        });
        let compact = compact_structured(&full, InitAsk::default());
        assert_eq!(compact["project_routing"], full["project_routing"]);
        assert_eq!(compact["resolved_scope"], full["resolved_scope"]);
        // An alert is never cut: its remedy is at its end.
        assert_eq!(compact["scope_alerts"], full["scope_alerts"]);
        assert_eq!(
            compact["working_set"],
            json!({
                "primary": {"project_id": PROJECT, "project_name": "app"},
                "related": [{"project_id": WORKSPACE, "project_name": "api"}],
                "suggested": [{"project_id": SESSION, "project_name": "web"}],
            })
        );
        // Its paths and sources are in the full answer, and `more` says so.
        assert!(compact["more"].as_str().unwrap().contains("working_set"));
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
                assert_eq!(excerpt.chars().count(), RELEVANT_EXCERPT_STEPS[0], "{name}");
                assert!(excerpt.ends_with('…'));
                assert!(sent["excerpt"]
                    .as_str()
                    .unwrap()
                    .starts_with(excerpt.trim_end_matches('…')));
            }
            // The rows come before the lessons and decisions that are not
            // urgent; the critical lesson is there with them.
            assert_eq!(compact["lessons"][0]["severity"], "critical", "{name}");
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
        // Rows are never dropped: the excerpts go down to their shortest.
        assert_eq!(shown.len(), 9);
        assert_eq!(shown[8]["id"], relevant_row(9)["id"]);
        assert_eq!(
            shown[0]["excerpt"].as_str().unwrap().chars().count(),
            RELEVANT_EXCERPT_STEPS[RELEVANT_EXCERPT_STEPS.len() - 1]
        );
    }

    #[test]
    fn lessons_and_decisions_give_way_before_the_ids_do() {
        let full = full_answer();
        let compact = compact_structured_with(&full, 150, o200k);
        for key in ["workspace_id", "project_id", "session_id", "resume_hint"] {
            assert_eq!(compact[key], full[key], "{key}");
        }
        // The critical lesson stays; the others and the decisions give way.
        assert_eq!(
            compact["lessons"].as_array().map(Vec::len),
            Some(1),
            "{compact}"
        );
        assert!(compact.get("recent_decisions").is_none(), "{compact}");
        let more = compact["more"].as_str().unwrap();
        assert!(more.contains("lesson_warnings") && more.contains("recent_decisions"));
    }

    #[test]
    fn a_small_answer_is_returned_whole_and_says_nothing_of_more() {
        let small = json!({"workspace_id": WORKSPACE, "project_id": PROJECT, "session_id": SESSION, "cached": true});
        assert_eq!(compact_structured(&small, InitAsk::default()), small);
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
        assert_eq!(cut_graphemes("fits", 4), None);
        assert_eq!(short_sentences("One. Two is longer. Three.", 12), "One. …");
        assert_eq!(short_sentences("One. Two.", 20), "One. Two.");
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
            // The cluster is the last character kept, or the first one left out.
            let kept = cut_graphemes(&format!("{}{cluster}bbb", "a".repeat(158)), 160).unwrap();
            assert_eq!(kept, format!("{}{cluster}…", "a".repeat(158)));
            let left = cut_graphemes(&format!("{}{cluster}bbb", "a".repeat(159)), 160).unwrap();
            assert_eq!(left, format!("{}…", "a".repeat(159)));
            let excerpt = format!("{}{cluster}{}", "a".repeat(158), "b".repeat(100));
            let mut full = full_answer();
            full["relevant_context"] = json!([
                multilingual_row(1, excerpt.repeat(3)),
                multilingual_row(2, excerpt.repeat(3)),
                multilingual_row(3, excerpt.repeat(3)),
            ]);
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
            {"id": "decision-0000001-a", "title": "Retry three times"},
            {"id": "decision-0000001-b", "title": "Park the job"},
        ]);
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(compact["recent_decisions"][0]["id"], "decision-0000001-a");
        assert_eq!(compact["recent_decisions"][1]["id"], "decision-0000001-b");
    }

    /// A decision the API flags as conflicting with another keeps the flag.
    #[test]
    fn a_decision_conflict_is_carried_with_the_decision() {
        let mut full = full_answer();
        let conflict = json!([{"summary": "Never retry a payment job", "relation": "contradicts"}]);
        full["recent_decisions"] = json!([
            {"id": "decision-1", "title": "Retry three times", "possible_conflicts": conflict},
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

    /// The text rendering says what the value says: every entry on a line
    /// of its own, a record with all of its fields.
    #[test]
    fn the_text_sections_say_what_the_value_says() {
        let lean = json!({
            "workspace_id": WORKSPACE,
            "user_preferences": [{"key": "commit_style", "value": "small commits"}, "Plain sentence."],
            "matched_skills": [{"name": "release-checklist", "priority": 90}],
            "lessons": [
                {"title": "Check the replica", "prevention": "Read its whole output.", "severity": "critical"},
                {"prevention": "No title here.", "severity": "high"},
            ],
            "recent_decisions": [
                {"id": "decision-1", "title": "Retry three times", "possible_conflicts": [{"summary": "Never retry a payment job"}]},
            ],
            "recent_memory": [],
            "relevant_context": [{"id": "row-1", "kind": "decision", "title": "Park the job", "excerpt": "Three retries, then parked.", "date": "2026-01-02", "personal": false}],
            "more": format!("{MORE_LINE_LEAD}project_brief"),
        });
        assert_eq!(
            text_sections(&lean),
            format!(
                "\n\nPreferences (follow them):\n- commit_style: small commits\n- Plain sentence.\
                 \n\nSkills to run now:\n- release-checklist; priority: 90\
                 \n\nLessons (apply them before acting):\n- [critical] Check the replica: Read its whole output.\n- [high] No title here.\
                 \n\nRecent decisions:\n- decision-1 Retry three times (possible conflict with: Never retry a payment job)\
                 \n\nRecent memory: none.\
                 \n\nRelevant to the context hint:\n- row-1 [decision] Park the job: Three retries, then parked.; date: 2026-01-02; personal: false\
                 \n\n{MORE_LINE_LEAD}project_brief"
            )
        );
        // Ids alone need no section: the handler's text has them.
        assert_eq!(text_sections(&json!({"workspace_id": WORKSPACE})), "");
    }

    /// Two lessons can share a title and ask for different things, and a
    /// lesson can have no title at all: each prevention is kept, the most
    /// severe first.
    #[test]
    fn same_title_does_not_discard_a_distinct_critical_prevention() {
        let mut full = full_answer();
        full["lesson_warnings"] = json!([
            {"lesson": {"title": "Before deploy", "prevention": "Run the replica check first.", "severity": "high"}},
            {"lesson": {"title": "Before deploy", "prevention": "Ask for approval in the release channel.", "severity": "critical"}},
            {"lesson": {"prevention": "Never tag a release without a second reviewer.", "severity": "critical"}},
        ]);
        for (name, estimate) in [
            ("proxy", proxy_tokens as fn(&str) -> usize),
            ("exact", o200k as fn(&str) -> usize),
        ] {
            let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, estimate);
            let preventions: Vec<&str> = compact["lessons"]
                .as_array()
                .expect("lessons")
                .iter()
                .filter_map(|lesson| lesson["prevention"].as_str())
                .collect();
            assert_eq!(
                preventions,
                [
                    "Ask for approval in the release channel.",
                    "Never tag a release without a second reviewer.",
                    "Run the replica check first.",
                ],
                "{name}: {compact}"
            );
        }
    }

    /// The API can send a lesson twice: a short record with its warning and
    /// the whole record among the high-priority lessons. The whole one is
    /// shown, once, whichever came first.
    #[test]
    fn a_complete_lesson_replaces_its_preview() {
        let whole = "Check the replica and read its whole output. Only then run the migration.";
        let preview = json!({"lesson": {"id": "lesson-1", "title": "Check the replica"}, "reason": "standing"});
        let complete = json!({"id": "lesson-1", "title": "Check the replica", "prevention": whole, "severity": "critical"});
        let mut full = full_answer();
        full["lesson_warnings"] = json!([preview]);
        full["high_priority_lessons"] = json!([complete]);
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(
            compact["lessons"],
            json!([{"title": "Check the replica", "prevention": whole, "severity": "critical"}]),
            "{compact}"
        );
        // Two different lessons with two ids stay two, whatever their titles.
        full["lesson_warnings"] = json!([
            {"lesson": {"id": "lesson-1", "title": "Check the replica", "prevention": "First.", "severity": "high"}},
            {"lesson": {"id": "lesson-2", "title": "Check the replica", "prevention": "Second.", "severity": "high"}},
        ]);
        full["high_priority_lessons"] = json!([]);
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(
            compact["lessons"].as_array().map(Vec::len),
            Some(2),
            "{compact}"
        );
    }

    /// Two records of one lesson: the one kept takes the more severe of the
    /// two severities and the more complete text, whichever record carries
    /// which and whichever comes first. A critical preview and a complete
    /// record without a severity make one critical lesson with the whole
    /// prevention, first, never shortened.
    #[test]
    fn a_merged_lesson_keeps_the_more_severe_severity_and_the_whole_text() {
        let whole =
            "Check the replica and read its whole output before the migration starts. ".repeat(5);
        let preview = json!({"id": "lesson-1", "title": "Check the replica", "prevention": "Short.", "severity": "critical"});
        let complete = json!({"id": "lesson-1", "prevention": whole});
        let low_complete = json!({"id": "lesson-1", "prevention": whole, "severity": "low"});
        let others: Vec<Value> = (1..=3)
            .map(|number| json!({"lesson": {"id": format!("other-{number}"), "title": format!("Other lesson {number}"), "prevention": "Keep the change small.", "severity": "medium"}}))
            .collect();
        for (label, warnings, high) in [
            (
                "preview first",
                json!([{"lesson": preview}]),
                json!([complete]),
            ),
            (
                "complete first",
                json!([{"lesson": complete}]),
                json!([preview]),
            ),
            (
                "a complete record that says low",
                json!([{"lesson": low_complete}]),
                json!([preview]),
            ),
        ] {
            let mut full = full_answer();
            let mut warnings = warnings.as_array().cloned().unwrap();
            warnings.extend(others.clone());
            full["lesson_warnings"] = json!(warnings);
            full["high_priority_lessons"] = high;
            for (name, estimate) in [
                ("proxy", proxy_tokens as fn(&str) -> usize),
                ("exact", o200k as fn(&str) -> usize),
            ] {
                let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, estimate);
                let lessons = compact["lessons"].as_array().expect("lessons");
                assert_eq!(
                    lessons[0],
                    json!({"title": "Check the replica", "prevention": whole.trim(), "severity": "critical"}),
                    "{label}, {name}: {compact}"
                );
                assert_eq!(
                    lessons
                        .iter()
                        .filter(|lesson| lesson["title"] == "Check the replica")
                        .count(),
                    1,
                    "{label}, {name}: {compact}"
                );
            }
        }
    }

    /// A record of `high_priority_lessons` that names no severity is a high
    /// lesson: it is kept whole and ranked before the medium ones, not cut or
    /// left out for them.
    #[test]
    fn a_high_priority_lesson_without_a_severity_is_kept_whole() {
        let whole = "Read the replica check's whole output before the migration starts. ".repeat(5);
        let mut full = full_answer();
        full["lesson_warnings"] = json!((1..=3)
            .map(|number| json!({"lesson": {"id": format!("other-{number}"), "title": format!("Other lesson {number}"), "prevention": "Keep the change small.", "severity": "medium"}}))
            .collect::<Vec<_>>());
        full["high_priority_lessons"] =
            json!([{"id": "lesson-1", "title": "Check the replica", "prevention": whole}]);
        for (name, estimate) in [
            ("proxy", proxy_tokens as fn(&str) -> usize),
            ("exact", o200k as fn(&str) -> usize),
        ] {
            let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, estimate);
            let lessons = compact["lessons"].as_array().expect("lessons");
            assert_eq!(
                lessons[0]["title"], "Check the replica",
                "{name}: {compact}"
            );
            assert_eq!(lessons[0]["prevention"], whole.trim(), "{name}: {compact}");
        }
    }

    /// The `more` line says what a follow-up passes on a connection that
    /// keeps no session: the folder or the ids, besides the hint.
    #[test]
    fn the_more_line_says_a_follow_up_without_a_session_passes_the_folder_or_ids() {
        let compact = compact_structured_with(&full_answer(), INIT_DEFAULT_TOKEN_BUDGET, o200k);
        let more = compact["more"].as_str().expect("more");
        assert!(more.contains("folder_path"), "{more}");
        assert!(more.contains("without a session"), "{more}");
    }

    /// A record that is kept without its other fields is named in `more`,
    /// and the names and the grounding handle the API can send in other
    /// places are kept.
    #[test]
    fn compact_inventory_names_nested_omissions() {
        let full = json!({
            "workspace_id": WORKSPACE,
            "project": {"id": PROJECT, "name": "app", "description": "The storefront"},
            "workspace_name": "Example Team",
            "project_name": "app",
            "data": {"grounding_handle": "handle-1"},
        });
        let compact = compact_structured_with(&full, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(compact["project"], json!({"id": PROJECT, "name": "app"}));
        let more = compact["more"].as_str().expect("more");
        assert!(more.contains("project"), "{more}");
        assert_eq!(compact["workspace_name"], "Example Team", "{compact}");
        assert_eq!(compact["project_name"], "app", "{compact}");
        assert_eq!(compact["grounding_handle"], "handle-1", "{compact}");
        // A record that is only its id and name is whole: nothing to name.
        let whole = json!({"workspace_id": WORKSPACE, "project": {"id": PROJECT, "name": "app"}});
        assert_eq!(compact_structured(&whole, InitAsk::default()), whole);
    }

    /// A list the call asked for by name is in the answer even when it is
    /// empty: "asked for, none" is not "not asked for".
    #[test]
    fn an_explicitly_requested_empty_list_is_in_the_answer() {
        let mut full = full_answer();
        full["recent_decisions"] = json!([]);
        full["recent_memory"] = json!([{"id": "event-1", "title": "The staging database moved"}]);
        let ask = InitAsk {
            recent_memory: false,
            decisions: true,
        };
        let compact = compact_structured_asked(&full, ask, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(compact["recent_decisions"], json!([]), "{compact}");
        assert!(compact.get("recent_memory").is_none(), "{compact}");
        assert!(compact["more"].as_str().unwrap().contains("recent_memory"));
        let ask = InitAsk {
            recent_memory: true,
            decisions: false,
        };
        full["recent_memory"] = json!([]);
        let compact = compact_structured_asked(&full, ask, INIT_DEFAULT_TOKEN_BUDGET, o200k);
        assert_eq!(compact["recent_memory"], json!([]), "{compact}");
    }
}
