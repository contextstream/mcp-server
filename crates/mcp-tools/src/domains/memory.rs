//! Memory domain tools: events, nodes, tasks, todos, diagrams, docs, transcripts.

use async_trait::async_trait;
use mcp_client::{
    ContextStreamClient, CreateDiagramParams, CreateDocParams, CreateMemoryNodeParams,
    CreateRoadmapParams, CreateTaskParams, CreateTodoParams, ImportMemoryEventsParams,
    ListTodosParams, MemorySearchParams, RoadmapMilestone, SearchTranscriptsParams,
    SupersedeMemoryNodeParams, UpdateDiagramParams, UpdateDocParams, UpdateMemoryEventParams,
    UpdateMemoryNodeParams, UpdateTaskParams, UpdateTodoParams,
};
use mcp_types::{
    tool::{ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Error, Result, ValidationReason,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing;
use uuid::Uuid;

use crate::domains::display_title::{one_line, quoted_body};
use crate::domains::excerpt::{AnswerText, OneLine, ReadCall, ITEM_CHARS};
use crate::domains::lookup::{
    self, Lookup, LookupAction, LookupCandidate, LookupContext, RecordKind,
};
use crate::domains::result_cache::{rendered_entry_fits, ResultCache};
use crate::domains::row_text::{cut_line, day, day_of, due_day, Shares, TextPart};
use crate::domains::scope::{
    attach_scope_recovery_metadata, recover_write_scope_after_project_error, resolve_read_scope,
    resolve_write_scope, ResolvedReadScope, ResolvedWriteScope,
};
use crate::domains::session::{deserialize_string_or_vec, is_not_found_error};
use crate::registry::ToolHandler;
use crate::schema::SchemaBuilder;
use mcp_client::SessionCaptureParams;

/// Per-process warm cache for `memory(action="search")`. The short TTL
/// preserves freshness; per-caller and per-entry bounds keep a shared gateway
/// warm without letting one caller or one oversized response consume the pool.
const MEMORY_SEARCH_CACHE_TTL: Duration = Duration::from_secs(30);
const MEMORY_SEARCH_CACHE_MAX_ENTRIES: usize = 64;
const MEMORY_SEARCH_CACHE_MAX_ENTRIES_PER_CALLER: usize = 8;
const MEMORY_SEARCH_CACHE_MAX_ENTRY_BYTES: usize = 128 * 1024;
const MEMORY_SEARCH_TOOL_TIMEOUT: Duration = Duration::from_secs(6);
const MEMORY_SEARCH_DOCS_TIMEOUT: Duration = Duration::from_millis(1_500);
const MEMORY_SEARCH_TEAM_DOCS_TIMEOUT: Duration = Duration::from_secs(4);
/// When the docs' lists read no further page, so that what they found is still
/// in time.
const MEMORY_SEARCH_DOCS_PAGES_TIME: Duration = Duration::from_secs(3);
const MEMORY_SEARCH_DOC_DETAIL_TIMEOUT: Duration = Duration::from_millis(750);
/// The most of a doc a memory search shows whose query names it.
const NAMED_DOC_CHARS: i64 = 12_000;

static MEMORY_SEARCH_RESULT_CACHE: OnceLock<ResultCache<(String, Value)>> = OnceLock::new();

fn memory_search_cache() -> &'static ResultCache<(String, Value)> {
    MEMORY_SEARCH_RESULT_CACHE
        .get_or_init(|| ResultCache::new(MEMORY_SEARCH_CACHE_TTL, MEMORY_SEARCH_CACHE_MAX_ENTRIES))
}

fn put_memory_search_cache(
    caller_identity: Option<&str>,
    cache_key: String,
    value: (String, Value),
) {
    let Some(caller_identity) = caller_identity else {
        return;
    };
    // An answer read through a link to another workspace is not kept (#487).
    if mcp_client::answer_reads_linked_workspaces(&value.1) {
        return;
    }
    if !rendered_entry_fits(&value.0, &value.1, MEMORY_SEARCH_CACHE_MAX_ENTRY_BYTES) {
        tracing::debug!("memory search result exceeded local cache entry budget");
        return;
    }
    memory_search_cache().put_partitioned(
        caller_identity,
        cache_key,
        value,
        MEMORY_SEARCH_CACHE_MAX_ENTRIES_PER_CALLER,
    );
}

fn current_memory_cache_identity() -> Option<String> {
    super::atlas_warm_cache::current_caller_cache_scope()
        .cache_identity()
        .map(str::to_string)
}

fn append_memory_cache_key_field(buffer: &mut Vec<u8>, name: &str, value: Option<&str>) {
    buffer.extend_from_slice(&(name.len() as u32).to_be_bytes());
    buffer.extend_from_slice(name.as_bytes());
    match value {
        Some(value) => {
            buffer.push(1);
            buffer.extend_from_slice(&(value.len() as u64).to_be_bytes());
            buffer.extend_from_slice(value.as_bytes());
        }
        None => buffer.push(0),
    }
}

async fn consume_grounding_memory_tool(session: &Arc<mcp_session::SessionManager>) {
    if let Some(fp) = session.state().await.folder_path.as_deref() {
        mcp_session::grounding_state::clear_grounding_consumed(fp);
    }
}

fn build_memory_search_cache_key(
    caller_identity: &str,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    query: &str,
    node_type: Option<&str>,
    limit: Option<i64>,
) -> String {
    memory_search_cache_key_at(
        caller_identity,
        workspace_id,
        project_id,
        query,
        node_type,
        limit,
        &mcp_client::memory_write_generation(),
        mcp_client::knowledge_link_generation(),
    )
}

/// [`build_memory_search_cache_key`] at the given memory-write and link generations.
#[allow(clippy::too_many_arguments)]
fn memory_search_cache_key_at(
    caller_identity: &str,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    query: &str,
    node_type: Option<&str>,
    limit: Option<i64>,
    memory_writes: &str,
    knowledge_links: u64,
) -> String {
    let workspace_id = workspace_id.map(|id| id.to_string());
    let project_id = project_id.map(|id| id.to_string());
    let limit = limit.map(|value| value.to_string());
    let mut canonical = Vec::new();
    append_memory_cache_key_field(&mut canonical, "version", Some("memory-search-local:v2"));
    append_memory_cache_key_field(&mut canonical, "caller_identity", Some(caller_identity));
    append_memory_cache_key_field(&mut canonical, "workspace_id", workspace_id.as_deref());
    append_memory_cache_key_field(&mut canonical, "project_id", project_id.as_deref());
    append_memory_cache_key_field(&mut canonical, "query", Some(query));
    append_memory_cache_key_field(&mut canonical, "node_type", node_type);
    append_memory_cache_key_field(&mut canonical, "limit", limit.as_deref());
    // A write by this caller changes the key: the search made before it is
    // not replayed after it (#464).
    append_memory_cache_key_field(&mut canonical, "memory_writes", Some(memory_writes));
    // So does a link change made in this process, by any caller: what the
    // linked workspaces add follows the links (#487).
    let knowledge_links = knowledge_links.to_string();
    append_memory_cache_key_field(&mut canonical, "knowledge_links", Some(&knowledge_links));
    format!(
        "memory-search-local:v2:{}",
        super::search::sha256_hex_bytes(&canonical)
    )
}

fn memory_search_cache_key_for_caller(
    caller_identity: Option<&str>,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    query: &str,
    node_type: Option<&str>,
    limit: Option<i64>,
) -> Option<String> {
    let caller_identity = caller_identity?;
    workspace_id?;
    Some(build_memory_search_cache_key(
        caller_identity,
        workspace_id,
        project_id,
        query,
        node_type,
        limit,
    ))
}

/// Per-process warm cache for `memory(action="search_transcripts")`.
const TRANSCRIPTS_SEARCH_CACHE_TTL: Duration = Duration::from_secs(30);
const TRANSCRIPTS_SEARCH_CACHE_MAX_ENTRIES: usize = 64;
const TRANSCRIPTS_SEARCH_CACHE_MAX_ENTRIES_PER_CALLER: usize = 8;
const TRANSCRIPTS_SEARCH_CACHE_MAX_ENTRY_BYTES: usize = 128 * 1024;

static TRANSCRIPTS_SEARCH_RESULT_CACHE: OnceLock<ResultCache<(String, Value)>> = OnceLock::new();

fn transcripts_search_cache() -> &'static ResultCache<(String, Value)> {
    TRANSCRIPTS_SEARCH_RESULT_CACHE.get_or_init(|| {
        ResultCache::new(
            TRANSCRIPTS_SEARCH_CACHE_TTL,
            TRANSCRIPTS_SEARCH_CACHE_MAX_ENTRIES,
        )
    })
}

fn put_transcripts_search_cache(
    caller_identity: Option<&str>,
    cache_key: String,
    value: (String, Value),
) {
    let Some(caller_identity) = caller_identity else {
        return;
    };
    if !rendered_entry_fits(&value.0, &value.1, TRANSCRIPTS_SEARCH_CACHE_MAX_ENTRY_BYTES) {
        tracing::debug!("transcripts search result exceeded local cache entry budget");
        return;
    }
    transcripts_search_cache().put_partitioned(
        caller_identity,
        cache_key,
        value,
        TRANSCRIPTS_SEARCH_CACHE_MAX_ENTRIES_PER_CALLER,
    );
}

fn build_transcripts_search_cache_key(
    caller_identity: &str,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    query: &str,
    limit: Option<i64>,
    atlas_search_available: bool,
) -> String {
    let workspace_id = workspace_id.map(|id| id.to_string());
    let project_id = project_id.map(|id| id.to_string());
    let limit = limit.map(|value| value.to_string());
    let atlas_search_available = if atlas_search_available { "1" } else { "0" };
    let mut canonical = Vec::new();
    append_memory_cache_key_field(
        &mut canonical,
        "version",
        Some("transcripts-search-local:v2"),
    );
    append_memory_cache_key_field(&mut canonical, "caller_identity", Some(caller_identity));
    append_memory_cache_key_field(&mut canonical, "workspace_id", workspace_id.as_deref());
    append_memory_cache_key_field(&mut canonical, "project_id", project_id.as_deref());
    append_memory_cache_key_field(&mut canonical, "query", Some(query));
    append_memory_cache_key_field(&mut canonical, "limit", limit.as_deref());
    append_memory_cache_key_field(
        &mut canonical,
        "atlas_search_available",
        Some(atlas_search_available),
    );
    format!(
        "transcripts-search-local:v2:{}",
        super::search::sha256_hex_bytes(&canonical)
    )
}

fn transcripts_search_cache_key_for_caller(
    caller_identity: Option<&str>,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    query: &str,
    limit: Option<i64>,
    atlas_search_available: bool,
) -> Option<String> {
    let caller_identity = caller_identity?;
    workspace_id?;
    Some(build_transcripts_search_cache_key(
        caller_identity,
        workspace_id,
        project_id,
        query,
        limit,
        atlas_search_available,
    ))
}

async fn enrich_transcript_search_with_atlas(
    provider: Option<Arc<dyn mcp_types::atlas_layer::AtlasSearchProvider>>,
    caller_identity: Option<&str>,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    query: &str,
    limit: Option<i64>,
    result: &mut Value,
) {
    let (Some(provider), Some(caller_identity), Some(workspace_id)) =
        (provider, caller_identity, workspace_id)
    else {
        return;
    };

    use mcp_types::atlas_layer::{AtlasSearchCollection, AtlasSearchScope};
    let mut atlas_scope = AtlasSearchScope::new(workspace_id)
        .with_user_scope(caller_identity)
        .with_collections(vec![AtlasSearchCollection::Transcripts]);
    if let Some(project_id) = project_id {
        atlas_scope = atlas_scope.with_project(project_id);
    }

    let limit = limit.unwrap_or(10).max(1) as usize;
    let atlas_lookup = tokio::time::timeout(
        Duration::from_millis(250),
        provider.fuzzy_text_search(query, &atlas_scope, limit.min(20)),
    )
    .await;
    if let Ok(Ok(hits)) = atlas_lookup {
        // Keep a defensive collection check even though the provider request
        // is already narrowed to transcripts.
        let transcript_hits: Vec<_> = hits
            .into_iter()
            .filter(|hit| hit.collection == AtlasSearchCollection::Transcripts)
            .collect();
        if !transcript_hits.is_empty() {
            if let Some(object) = result.as_object_mut() {
                if let Ok(hits_value) = serde_json::to_value(&transcript_hits) {
                    object.insert("atlas_search_hits".to_string(), hits_value);
                    object.insert(
                        "atlas_search_origin".to_string(),
                        serde_json::json!("atlas_search_lucene"),
                    );
                }
            }
        }
    }
}

/// Node types for memory. Extended in the Phase 3 + 4 taxonomy expansion to
/// include `goal`, `risk`, `term` — distilled OKR / risk register / glossary
/// summaries. Full structured records live in dedicated tables (`goals`,
/// `risks`) or as docs (`doc_type='glossary'`); these node types are the
/// short-form distilled signals.
const VALID_NODE_TYPES: &[&str] = &[
    "fact",
    "decision",
    "preference",
    "constraint",
    "habit",
    "lesson",
    "goal",
    "risk",
    "term",
];

const DOC_LOCAL_SWEEP_SCORE: i64 = 650;

async fn resolve_target_project_input(
    session: &mcp_session::SessionManager,
    target_project: Option<&str>,
) -> Result<Option<String>> {
    let Some(target_name) = target_project
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };

    if !session.has_child_projects().await {
        return Err(Error::Validation(format!(
            "target_project '{}' requires init from a multi-project parent folder first",
            target_name
        )));
    }

    if let Some(child) = session.resolve_child_project_by_name(target_name).await {
        return Ok(Some(child.project_id));
    }

    let mut available = session
        .get_child_projects()
        .await
        .into_keys()
        .collect::<Vec<_>>();
    available.sort();

    Err(Error::Validation(format!(
        "Unknown target_project '{}'. Available child projects: {}",
        target_name,
        if available.is_empty() {
            "none".to_string()
        } else {
            available.join(", ")
        }
    )))
}

fn normalize_node_type(input: &str) -> Result<String> {
    let normalized = input.trim().to_lowercase();
    match normalized.as_str() {
        "fact" | "insight" | "note" => Ok("Fact".to_string()),
        "decision" => Ok("Decision".to_string()),
        "preference" => Ok("Preference".to_string()),
        "constraint" => Ok("Constraint".to_string()),
        "habit" => Ok("Habit".to_string()),
        "lesson" => Ok("Lesson".to_string()),
        "goal" => Ok("Goal".to_string()),
        "risk" => Ok("Risk".to_string()),
        "term" => Ok("Term".to_string()),
        _ => Err(Error::Validation(format!(
            "Invalid node_type: {} (expected one of: {})",
            input,
            VALID_NODE_TYPES.join(", ")
        ))),
    }
}

fn extract_collection_array(value: &Value) -> Option<&Vec<Value>> {
    if let Some(arr) = value.as_array() {
        return Some(arr);
    }

    let obj = value.as_object()?;

    for key in [
        "items",
        "results",
        "todos",
        "tasks",
        "events",
        "nodes",
        "diagrams",
        "docs",
        "transcripts",
    ] {
        if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
            return Some(arr);
        }
    }

    obj.get("data").and_then(extract_collection_array)
}

/// The collection array `extract_collection_array` finds, for editing.
fn extract_collection_array_mut(value: &mut Value) -> Option<&mut Vec<Value>> {
    if value.is_array() {
        return value.as_array_mut();
    }
    let key = [
        "items",
        "results",
        "todos",
        "tasks",
        "events",
        "nodes",
        "diagrams",
        "docs",
        "transcripts",
    ]
    .into_iter()
    .find(|key| value.get(*key).is_some_and(Value::is_array));
    match key {
        Some(key) => value.get_mut(key)?.as_array_mut(),
        None => extract_collection_array_mut(value.get_mut("data")?),
    }
}

/// The most matches `POST /transcripts/search` returns; `offset` pages
/// through them (#462).
const TRANSCRIPT_SEARCH_MAX: usize = 50;

/// Keep one page of transcript matches in `result` and say which (#462). The
/// search has no offset, so the caller fetched `offset + page_size + 1` (at
/// most `TRANSCRIPT_SEARCH_MAX`) and this cuts the page out.
fn page_transcript_matches(
    result: &mut Value,
    offset: usize,
    page_size: usize,
    asked_limit: Option<i64>,
) -> String {
    let Some(items) = extract_collection_array_mut(result) else {
        return "Found 0 matching transcripts.".to_string();
    };
    let fetched = items.len();
    let reached_max = fetched >= TRANSCRIPT_SEARCH_MAX;
    let end = (offset + page_size).min(fetched);
    let page: Vec<Value> = items.drain(..).skip(offset).take(page_size).collect();
    *items = page;
    let shown = items.len();
    let mut text = if shown == 0 && offset > 0 && reached_max {
        format!(
            "Offset {offset} is past the {TRANSCRIPT_SEARCH_MAX} best matches the transcript search returns. Narrow the query to reach others."
        )
    } else if shown == 0 && offset > 0 && fetched > 0 {
        format!(
            "Offset {offset} is past the end of the {fetched} matching transcripts; pass an offset below {fetched}."
        )
    } else if fetched > end {
        format!(
            "Showing matches {}\u{2013}{end}. Pass offset={end} for more.",
            offset + 1
        )
    } else if offset > 0 {
        format!("Showing matches {}\u{2013}{end} of {fetched}.", offset + 1)
    } else {
        format!("Found {shown} matching transcripts.")
    };
    if shown > 0 && reached_max && fetched <= end {
        text.push_str(&format!(
            " The search returns its {TRANSCRIPT_SEARCH_MAX} best matches; narrow the query to reach others."
        ));
    }
    if asked_limit.is_some_and(|limit| limit > TRANSCRIPT_SEARCH_MAX as i64) {
        text.push_str(&format!(" limit is at most {TRANSCRIPT_SEARCH_MAX} here."));
    }
    text
}

/// Leaves the conversations themselves out of a page of transcripts, listed or
/// matched: the API sends each whole, and a few long ones come to megabytes. The
/// text quotes what matched, and `get_transcript` reads one conversation.
fn drop_matched_conversations(result: &mut Value) {
    for item in extract_collection_array_mut(result).into_iter().flatten() {
        let Some(item) = item.as_object_mut() else {
            continue;
        };
        let Some(Value::Array(messages)) = item.remove("messages") else {
            continue;
        };
        item.entry("message_count")
            .or_insert_with(|| messages.len().into());
    }
}

fn extract_metadata_str<'a>(item: &'a Value, field: &str) -> Option<&'a str> {
    item.get("metadata")
        .and_then(|value| value.get(field))
        .and_then(|value| value.as_str())
}

fn extract_display_title(node: &Value) -> String {
    crate::domains::display_title::extract_display_title(node)
}

fn extract_memory_result_type(item: &Value) -> String {
    for field in ["node_type", "type", "event_type"] {
        if let Some(value) = item.get(field).and_then(|v| v.as_str()) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }

    for field in ["node_type", "original_type", "event_type", "type"] {
        if let Some(value) = extract_metadata_str(item, field) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }

    if let Some(value) = item.get("result_type").and_then(|v| v.as_str()) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    "unknown".to_string()
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut preview = trimmed.replace('\n', " ");
    if preview.chars().count() > max_chars {
        preview = format!("{}...", preview.chars().take(max_chars).collect::<String>());
    }
    preview
}

fn extract_content_preview(item: &Value) -> Option<String> {
    for field in ["content", "details", "description"] {
        if let Some(raw) = item.get(field).and_then(|v| v.as_str()) {
            let preview = truncate_preview(raw, 150);
            if !preview.is_empty() {
                return Some(preview);
            }
        }
    }

    for field in ["summary", "content", "details", "description"] {
        if let Some(raw) = extract_metadata_str(item, field) {
            let preview = truncate_preview(raw, 150);
            if !preview.is_empty() {
                return Some(preview);
            }
        }
    }

    item.get("highlights")
        .and_then(|v| v.as_array())
        .and_then(|values| values.first())
        .and_then(|value| value.as_str())
        .map(|value| truncate_preview(value, 150))
        .filter(|value| !value.is_empty())
}

// What `memory(action="search")` shows of each hit, in its text.
//
// The tool shows what the API returns and masks nothing: a token pasted
// into a note is shown as stored, up to the bound below. Personal notes are
// filtered by the API before the tool sees them; the tool has no visibility
// rule of its own.

/// The most characters of excerpt one hit shows.
const MEMORY_EXCERPT_CHARS: usize = ITEM_CHARS;

/// The most characters of excerpt the whole answer shows. A hit may show an
/// equal share of what the hits before it have left, so with up to five hits
/// each shows up to [`MEMORY_EXCERPT_CHARS`], with ten at least 600.
const MEMORY_EXCERPT_BUDGET: usize = 6_000;

/// The most characters of a hit's text that are looked through for the
/// passage its excerpt starts from. A doc may hold two million.
const MEMORY_HIT_TEXT_READ: usize = 256 * 1024;

/// A longer text than this is read from the line that answers the query best,
/// for this many characters.
const MEMORY_HIT_PASSAGE_CHARS: usize = 8 * 1024;

/// A hit's own text or the passage of it that is read, whether more of the
/// record stands before it, and whether it continues past what is held here.
struct HitText {
    text: String,
    starts_inside: bool,
    continues: bool,
}

/// The value of `key` in a JSON object written as text, read up to its end
/// or, when the text was cut inside it, up to the cut: `(value, cut)`.
/// `None` when the key is absent or its value is no string.
fn json_string_value(text: &str, key: &str) -> Option<(String, bool)> {
    let at = text.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = text[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut value = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some((value, false)),
            '\\' => match chars.next() {
                Some('n') | Some('r') => value.push('\n'),
                Some('t') => value.push('\t'),
                Some('b') | Some('f') => {}
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    let Some(code) = (hex.len() == 4)
                        .then(|| u32::from_str_radix(&hex, 16).ok())
                        .flatten()
                    else {
                        return Some((value, true));
                    };
                    // Half of a surrogate pair decodes to nothing and is
                    // not shown.
                    if let Some(decoded) = char::from_u32(code) {
                        value.push(decoded);
                    }
                }
                Some(other) => value.push(other),
                None => return Some((value, true)),
            },
            other => value.push(other),
        }
    }
    Some((value, true))
}

/// The record's own text as the API returns it in a search hit: an event's
/// content (`metadata.content_preview`, which the API cuts at 1,024 bytes
/// with no mark), a node's `details`. A note written as JSON (a session's
/// stop hook) shows its message, read from the cut JSON too; one without a
/// message has no text. Raw JSON is never the text. A doc's text is its
/// `content`; of a text longer than [`MEMORY_HIT_PASSAGE_CHARS`] only the
/// passage around the line that holds most of `wanted` is read
/// ([`passage_of`]).
fn memory_hit_text(item: &Value, wanted: &HashSet<String>) -> Option<HitText> {
    let fields = [
        item.get("content"),
        item.get("details"),
        item.get("metadata").and_then(|m| m.get("content_preview")),
        item.get("metadata").and_then(|m| m.get("details")),
        item.get("metadata").and_then(|m| m.get("content")),
    ];
    let raw = fields
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|text| !text.is_empty())?;
    let (raw, read_cut) = match raw.char_indices().nth(MEMORY_HIT_TEXT_READ) {
        Some((end, _)) => (&raw[..end], true),
        None => (raw, false),
    };
    if raw.starts_with('{') || raw.starts_with('[') {
        let (message, cut) = match serde_json::from_str::<Value>(raw) {
            Ok(value) => (
                value
                    .get("last_assistant_message")
                    .and_then(Value::as_str)
                    .map(str::to_string)?,
                false,
            ),
            Err(_) => json_string_value(raw, "last_assistant_message")?,
        };
        if message.trim().is_empty() {
            return None;
        }
        return Some(HitText {
            text: message,
            starts_inside: false,
            continues: cut || read_cut,
        });
    }
    let (passage, starts_inside, cut) = passage_of(raw, wanted, &extract_display_title(item));
    Some(HitText {
        text: passage.to_string(),
        starts_inside,
        continues: cut || read_cut,
    })
}

/// The part of `text` an excerpt is made from: `(part, whether text stands
/// before it, whether text stands after it)`. A text of up to
/// [`MEMORY_HIT_PASSAGE_CHARS`] is read whole; of a longer one, the line that
/// holds most of the `wanted` words (the first of equals) with the line
/// before it, and what follows. A first line that only repeats the record's
/// title is left out: the title stands above the excerpt.
fn passage_of<'a>(text: &'a str, wanted: &HashSet<String>, title: &str) -> (&'a str, bool, bool) {
    let title = bare_heading(title);
    let text = match text.split_once('\n') {
        Some((first, rest)) if !title.is_empty() && bare_heading(first) == title => {
            rest.trim_start()
        }
        _ => text,
    };
    if text.char_indices().nth(MEMORY_HIT_PASSAGE_CHARS).is_none() {
        return (text, false, false);
    }
    let stems: Vec<&str> = wanted.iter().take(64).map(String::as_str).collect();
    // The best line so far: (words of the query, its start, the start of the
    // line before it).
    let mut best = (0, 0, 0);
    let mut at = 0;
    let mut before = 0;
    let mut stem = String::new();
    for line in text.split_inclusive('\n') {
        let mut found = 0u64;
        for word in line.split(|ch: char| !ch.is_alphanumeric()) {
            stem.clear();
            stem.extend(word.chars().flat_map(char::to_lowercase).take(4));
            if let Some(index) = stems.iter().position(|wanted| **wanted == *stem) {
                found |= 1 << index;
            }
        }
        if found.count_ones() > best.0 {
            best = (found.count_ones(), at, before);
        }
        if !line.trim().is_empty() {
            before = at;
        }
        at += line.len();
    }
    // Not the line before it when that one alone fills the part: the words
    // that were looked for would stand behind its end.
    let line_ends = best.1 + text[best.1..].find('\n').unwrap_or(text.len() - best.1);
    let fits = |part: &str| part.char_indices().nth(MEMORY_HIT_PASSAGE_CHARS).is_none();
    let line = &text[best.1..line_ends];
    let start = if fits(&text[best.2..line_ends]) {
        best.2
    } else if fits(line) {
        best.1
    } else {
        best.1 + sentence_with(line, &stems)
    };
    let part = &text[start..];
    let end = part
        .char_indices()
        .nth(MEMORY_HIT_PASSAGE_CHARS)
        .map_or(part.len(), |(end, _)| end);
    (&part[..end], start > 0, end < part.len())
}

/// Where in `line` the sentence starts that holds the first word whose stem is
/// one of `stems`, or a few words before that one when the sentence began long
/// before it.
fn sentence_with(line: &str, stems: &[&str]) -> usize {
    const LONG_BEFORE: usize = 600;
    const WORDS_BEFORE: usize = 12;
    let word = line
        .split(|ch: char| !ch.is_alphanumeric())
        .find(|word| {
            let stem: String = word.chars().flat_map(char::to_lowercase).take(4).collect();
            stems.contains(&stem.as_str())
        })
        .map_or(0, |word| word.as_ptr() as usize - line.as_ptr() as usize);
    let sentence = line[..word].rfind(". ").map_or(0, |dot| dot + 2);
    if word - sentence <= LONG_BEFORE {
        return sentence;
    }
    line[sentence..word]
        .char_indices()
        .rev()
        .filter(|(_, ch)| ch.is_whitespace())
        .nth(WORDS_BEFORE)
        .map_or(word, |(at, ch)| sentence + at + ch.len_utf8())
}

/// A heading or a title without its marks (`# `, `**`), in lower case, to
/// tell whether two say the same.
fn bare_heading(line: &str) -> String {
    line.trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '#' | '*' | '_' | ':'))
        .to_lowercase()
}

/// Words a full stop follows without ending a sentence.
const NOT_A_SENTENCE_END: &[&str] = &[
    "e.g", "i.e", "etc", "vs", "cf", "no", "nr", "approx", "incl", "esp", "al", "fig", "mr", "mrs",
    "ms", "dr", "st",
];

/// Whether the full stop after `word` ends a sentence: not after an
/// abbreviation, a single letter or a number of up to three digits (a list
/// number).
fn full_stop_ends_sentence(word: &str) -> bool {
    let word = word.trim_start_matches(['(', '"', '\'']).to_lowercase();
    !(NOT_A_SENTENCE_END.contains(&word.as_str())
        || (word.chars().count() == 1 && word.chars().all(char::is_alphabetic))
        || (!word.is_empty() && word.len() <= 3 && word.chars().all(|ch| ch.is_ascii_digit())))
}

/// The text's sentences, verbatim but for runs of whitespace made one space:
/// a line ends one, as does `.`, `!` or `?` before a space (a full stop not
/// after an abbreviation or a list number).
fn hit_sentences(text: &str) -> Vec<String> {
    let mut sentences = Vec::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let mut current: Vec<&str> = Vec::new();
        for word in &words {
            current.push(word);
            let ends = match word.chars().last() {
                Some('!') | Some('?') => true,
                Some('.') => full_stop_ends_sentence(&word[..word.len() - 1]),
                _ => false,
            };
            if ends {
                sentences.push(current.join(" "));
                current.clear();
            }
        }
        if !current.is_empty() {
            sentences.push(current.join(" "));
        }
    }
    sentences
}

/// The query's words as a sentence is matched against them: words of four
/// letters or more but the question's own, by their first four letters
/// (`merge` matches `merging`).
fn query_stems(text: &str) -> HashSet<String> {
    const SKIP: &[&str] = &[
        "what", "when", "where", "which", "with", "that", "this", "from", "have", "does", "there",
        "their", "they", "them", "then", "would", "could", "should", "about", "into", "your",
        "were", "been", "will", "after", "before", "because", "need", "also",
    ];
    text.split(|ch: char| !ch.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|word| word.chars().count() >= 4 && !SKIP.contains(&word.as_str()))
        .map(|word| word.chars().take(4).collect())
        .collect()
}

/// Whether a sentence gives a reason: `because`, `therefore`, `reason`,
/// `rationale`, `chose`, `decided`, `due to`, `in order to`, `so that`,
/// `to avoid`, `Why:`, or `since` not before a year or a version.
fn gives_a_reason(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    if lower.contains("why:") {
        return true;
    }
    let words: Vec<&str> = lower
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    words.iter().enumerate().any(|(index, word)| {
        let next = words.get(index + 1).copied().unwrap_or_default();
        let after = words.get(index + 2).copied().unwrap_or_default();
        match *word {
            "because" | "therefore" | "reason" | "reasons" | "rationale" | "chose" | "decided" => {
                true
            }
            "due" | "so" => matches!((*word, next), ("due", "to") | ("so", "that")),
            "in" => next == "order" && after == "to",
            "to" => next == "avoid",
            "since" => {
                let year_or_version = next.starts_with(|ch: char| ch.is_ascii_digit())
                    || (next.starts_with('v')
                        && next[1..].starts_with(|ch: char| ch.is_ascii_digit()));
                !next.is_empty() && !year_or_version
            }
            _ => false,
        }
    })
}

/// What a memory hit shows in the text, within `bound` characters (and the
/// marks of a cut): its own text, whole when it fits. Otherwise, for a
/// question that asks why, the sentence that gives a reason where it and the
/// sentence before it hold most of the query's words, whole, and the
/// sentence before it when room remains; for another question the sentence
/// with most of the query's words, and the next one when room remains; with
/// none of the query's words, the start. A cut is marked at both ends with
/// `...`. `None` when the hit has no text of its own.
fn memory_hit_excerpt(item: &Value, query: &str, bound: usize) -> Option<String> {
    let wanted = query_stems(query);
    let hit = memory_hit_text(item, &wanted)?;
    let sentences = hit_sentences(&hit.text);
    if sentences.is_empty() {
        return None;
    }
    let chars = |text: &str| text.chars().count();
    let marked = |shown: &str, starts_cut: bool, ends_cut: bool| {
        format!(
            "{}{shown}{}",
            if starts_cut { "... " } else { "" },
            if ends_cut { " ..." } else { "" }
        )
    };
    let whole = sentences.join(" ");
    if chars(&whole) <= bound {
        return Some(marked(&whole, hit.starts_inside, hit.continues));
    }
    let covered = |range: std::ops::RangeInclusive<usize>| {
        let mut stems = HashSet::new();
        for index in range {
            stems.extend(query_stems(&sentences[index]));
        }
        stems.intersection(&wanted).count()
    };
    let asks_why = query
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|word| matches!(word.to_lowercase().as_str(), "why" | "reason" | "rationale"));
    let mut anchor: Option<usize> = None;
    let mut best = 0;
    if asks_why {
        for index in (0..sentences.len()).filter(|index| gives_a_reason(&sentences[*index])) {
            let score = covered(index.saturating_sub(1)..=index);
            if score > best {
                best = score;
                anchor = Some(index);
            }
        }
    }
    let reason_found = anchor.is_some();
    if !reason_found {
        for index in 0..sentences.len() {
            let score = covered(index..=index);
            if score > best {
                best = score;
                anchor = Some(index);
            }
        }
    }
    let anchor = anchor.unwrap_or(0);
    let mut first = anchor;
    let mut last = anchor;
    let mut shown = sentences[anchor].clone();
    let mut cut_inside = false;
    if chars(&shown) > bound {
        shown = shown
            .chars()
            .take(bound)
            .collect::<String>()
            .trim_end()
            .to_string();
        cut_inside = true;
    } else {
        // The sentence before a reason; else the sentences after.
        if reason_found && anchor > 0 {
            let before = &sentences[anchor - 1];
            if chars(before) + 1 + chars(&shown) <= bound {
                shown = format!("{before} {shown}");
                first = anchor - 1;
            }
        }
        while last + 1 < sentences.len() && chars(&shown) + 1 + chars(&sentences[last + 1]) <= bound
        {
            shown = format!("{shown} {}", sentences[last + 1]);
            last += 1;
        }
    }
    Some(marked(
        &shown,
        first > 0 || hit.starts_inside,
        cut_inside || last + 1 < sentences.len() || hit.continues,
    ))
}

/// The excerpt each row of an answer shows, by its id: a memory's own text or
/// a doc's, the part of it that answers the query. Each within an equal share
/// of what the rows before it left of the answer's budget.
fn memory_hit_excerpts(
    query: &str,
    memory_results: &[Value],
    docs: &[Value],
    shown: &[Value],
) -> HashMap<String, String> {
    let mut shares = Shares::new(MEMORY_EXCERPT_BUDGET, shown.len(), 0, MEMORY_EXCERPT_CHARS);
    let mut excerpts = HashMap::new();
    for row in shown {
        let bound = shares.next();
        let Some(id) = row.get("id").and_then(Value::as_str) else {
            shares.took(0);
            continue;
        };
        let record = if is_doc_row(row) {
            docs.iter()
                .find(|doc| doc.get("id").and_then(Value::as_str) == Some(id))
        } else {
            memory_results
                .iter()
                .find(|item| extract_memory_result_id(item) == id)
        };
        let Some(excerpt) = record.and_then(|item| memory_hit_excerpt(item, query, bound)) else {
            shares.took(0);
            continue;
        };
        shares.took(
            excerpt
                .trim_start_matches("... ")
                .trim_end_matches(" ...")
                .chars()
                .count(),
        );
        excerpts.insert(id.to_string(), excerpt);
    }
    excerpts
}

fn extract_memory_result_id(item: &Value) -> String {
    item.get("id")
        .or_else(|| item.get("node_id"))
        .and_then(|v| v.as_str())
        .or_else(|| extract_metadata_str(item, "node_id"))
        .unwrap_or("unknown")
        .to_string()
}

fn extract_memory_result_score(item: &Value) -> i64 {
    item.get("score")
        .and_then(|v| v.as_f64())
        .map(|score| (score * 300.0).round() as i64)
        .unwrap_or(0)
}

/// How the API pages a list: how many rows a page has when the call names no
/// limit, and whether it is read by page number, not from a row on. A list
/// made here of several workspaces has neither.
fn list_paging(entity_name: &str) -> (Option<usize>, bool) {
    match entity_name {
        "tasks" => (Some(50), false),
        "diagrams" => (Some(30), true),
        "events" | "memory nodes" | "docs" | "transcripts" | "todos" => (Some(20), true),
        _ => (None, false),
    }
}

/// Where a page of a list sits and how to get the next one (#411). Uses
/// the API's total when it covers what was shown, and what it says of more
/// rows or a full page otherwise.
fn paging_footer(
    entity_name: &str,
    result: &Value,
    offset: Option<i64>,
    limit: Option<i64>,
) -> String {
    let shown = extract_collection_array(result).map_or(0, Vec::len);
    if shown == 0 {
        return String::new();
    }
    let number = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|number| usize::try_from(number).ok())
    };
    let (usual_size, by_page) = list_paging(entity_name);
    let page_size = limit
        .filter(|limit| *limit > 0)
        .and_then(|limit| usize::try_from(limit).ok())
        .or_else(|| number("per_page"))
        .or(usual_size)
        // The API gives no more than this in one page.
        .map(|size| size.clamp(1, 100));
    let asked = usize::try_from(offset.unwrap_or(0).max(0)).unwrap_or(0);
    // A list that is read by page number starts where the page does that the
    // offset falls into. One that says where it starts is taken at its word.
    let start = match (number("offset"), page_size) {
        (Some(start), _) => start,
        (None, Some(size)) if by_page => asked - asked % size,
        _ => asked,
    };
    let end = start + shown;
    let total = number("total").filter(|total| *total >= end);
    let full_page = page_size.is_some_and(|size| shown >= size);
    let more = result.get("has_more").and_then(Value::as_bool) == Some(true)
        || total.map_or(full_page, |total| end < total);
    let next = number("next_offset").unwrap_or(match page_size {
        Some(size) if by_page => start + size.max(shown),
        _ => end,
    });
    let range = format!("Showing {}–{end}", start + 1);
    match (total, more) {
        (Some(total), true) => format!("\n{range} of {total}. Pass offset={next} for more."),
        (None, true) => format!("\n{range}. Pass offset={next} for more."),
        (Some(total), false) if start > 0 => format!("\n{range} of {total} (the end)."),
        (None, false) if start > 0 => format!("\n{range} (the end)."),
        _ => String::new(),
    }
}

/// One line per transcript a search matched (#390): title, id, client, when
/// it started and its size, then the first message that holds the query, or,
/// for a query no message holds word for word (a question), the passages that
/// hold its parts ([`question_passages`]).
fn format_transcript_matches(result: &Value, query: &str, offset: usize) -> String {
    let Some(items) = extract_collection_array(result) else {
        return String::new();
    };
    let needle = query.trim().to_lowercase();
    let parts = question_parts(query);
    let mut text = String::new();
    // The page is at most TRANSCRIPT_SEARCH_MAX rows, numbered by position.
    let mut shows_a_message = false;
    for (i, item) in items.iter().enumerate() {
        // Each message with its number in the conversation, as `get_transcript`
        // numbers them.
        let contents: Vec<(usize, &str)> = item
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(at, message)| Some((at + 1, message.get("content")?.as_str()?)))
            .collect();
        text.push_str(&format!(
            "\n{}. **{}** (id: {}){}",
            offset + i + 1,
            extract_display_title(item),
            one_line(item.get("id").and_then(Value::as_str).unwrap_or("")),
            transcript_facts(item),
        ));
        // A literal is looked for in every message (one plain find each): it
        // is often in the middle of a long conversation, in a tool's output or
        // an error.
        let snippet = contents.iter().find_map(|(number, content)| {
            let at = content.to_lowercase().find(&needle)?;
            // Lowercasing can move byte offsets; a miss starts at 0.
            let start = content.get(..at).map_or(0, |before| {
                before.char_indices().rev().nth(40).map_or(0, |(i, _)| i)
            });
            let excerpt: String = content[start..].chars().take(160).collect();
            Some((*number, one_line(&excerpt)))
        });
        let passages = match snippet {
            Some(snippet) => vec![snippet],
            // A question's passages weigh windows in every message they read,
            // so they read at most TRANSCRIPT_MATCH_SCAN_BYTES of it.
            None => question_passages(&transcript_scan_pieces(&contents), &parts),
        };
        for (number, passage) in passages {
            shows_a_message = true;
            text.push_str(&format!("\n   …{}… (message {number})", passage.trim()));
        }
    }
    if !items.is_empty() {
        text.push_str(
            "\n\nmemory(action=\"get_transcript\", transcript_id=\"<id>\") reads one from its start",
        );
        if shows_a_message {
            text.push_str("; offset=<a message's number less one> starts at that message");
        }
        text.push('.');
    }
    text
}

/// The most of a transcript's messages a question's passages are looked for
/// in, in bytes: half from the conversation's start and half from its end,
/// where its request and its closing summary are, so a transcript of up to
/// this size is read whole. The API answers whole transcripts: a page of ten
/// 1 MB transcripts whose messages are full of a question's parts took 2.6 s
/// to excerpt in a test build, weighing windows in all 10 MB. A literal is
/// still looked for in every message.
const TRANSCRIPT_MATCH_SCAN_BYTES: usize = 128 * 1024;

/// What a question's passages read of `contents` (a transcript's messages, each
/// with its number), in the conversation's order: the messages from the start while they fit half of
/// [`TRANSCRIPT_MATCH_SCAN_BYTES`], then the messages from the end while they
/// fit the other half, the last message of each half cut at a character
/// boundary to what is left.
fn transcript_scan_pieces<'a>(contents: &[(usize, &'a str)]) -> Vec<(usize, &'a str)> {
    fn cut_to(text: &str, max: usize) -> &str {
        if text.len() <= max {
            return text;
        }
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    }
    let head_budget = TRANSCRIPT_MATCH_SCAN_BYTES / 2;
    let tail_budget = TRANSCRIPT_MATCH_SCAN_BYTES - head_budget;
    let mut pieces = Vec::new();
    let mut used = 0;
    let mut next = 0;
    while next < contents.len() && used < head_budget {
        let (number, content) = contents[next];
        let piece = cut_to(content, head_budget - used);
        used += piece.len();
        pieces.push((number, piece));
        next += 1;
    }
    let mut tail = Vec::new();
    let mut used = 0;
    let mut last = contents.len();
    while last > next && used < tail_budget {
        last -= 1;
        let (number, content) = contents[last];
        let piece = cut_to(content, tail_budget - used);
        used += piece.len();
        tail.push((number, piece));
    }
    pieces.extend(tail.into_iter().rev());
    pieces
}

/// Words that say nothing about what a conversation held: English function
/// words, question words, and the words a person uses to point at a past
/// conversation. The API's transcript search drops the same words when it
/// looks up a question by its parts.
const QUESTION_STOPWORDS: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "ago",
    "all",
    "also",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "chat",
    "conversation",
    "could",
    "did",
    "discuss",
    "discussed",
    "do",
    "does",
    "doing",
    "done",
    "down",
    "during",
    "each",
    "earlier",
    "either",
    "else",
    "ever",
    "every",
    "few",
    "for",
    "from",
    "further",
    "get",
    "gets",
    "got",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "him",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "last",
    "let",
    "like",
    "made",
    "make",
    "many",
    "may",
    "me",
    "might",
    "more",
    "most",
    "much",
    "must",
    "my",
    "need",
    "needed",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "one",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "out",
    "over",
    "own",
    "please",
    "previous",
    "previously",
    "recall",
    "remember",
    "same",
    "session",
    "sessions",
    "shall",
    "she",
    "should",
    "so",
    "some",
    "such",
    "talk",
    "talked",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "today",
    "too",
    "transcript",
    "transcripts",
    "under",
    "until",
    "up",
    "upon",
    "us",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "whether",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "with",
    "within",
    "without",
    "would",
    "yes",
    "yesterday",
    "yet",
    "you",
    "your",
    "yours",
];

/// At most this many parts of a question are looked for.
const QUESTION_PARTS_MAX: usize = 12;
/// A passage starts this many characters before the part it was found by.
const QUESTION_PASSAGE_LEAD_CHARS: usize = 40;
/// A passage is at most this many characters.
const QUESTION_PASSAGE_CHARS: usize = 280;
/// At most this many passages per transcript, and per message.
const QUESTION_PASSAGES_MAX: usize = 3;
const QUESTION_PASSAGES_PER_MESSAGE: usize = 2;

/// One part of a question: a quoted phrase (its words in order) or a content
/// word, which a word of ASCII letters and digits matches by its stem.
#[derive(Debug, Clone, PartialEq)]
struct QuestionPart {
    words: Vec<String>,
    prefix: bool,
}

/// A word's stem, when the word is ASCII letters and digits and the stem keeps
/// four characters: one ending of `ing`, `ed`, `es` or `s` comes off, then a
/// final `e` ("merge", "merged" and "merging" all give `merg`).
fn question_stem(word: &str) -> Option<String> {
    if !word
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    {
        return None;
    }
    let mut stem = word;
    for (suffix, min_len) in [("ing", 6), ("ed", 5), ("es", 5), ("s", 4)] {
        if stem.len() >= min_len
            && stem.ends_with(suffix)
            && !(suffix == "s" && stem.ends_with("ss"))
        {
            stem = &stem[..stem.len() - suffix.len()];
            break;
        }
    }
    if stem.len() >= 5 && stem.ends_with('e') {
        stem = &stem[..stem.len() - 1];
    }
    (stem.len() >= 4).then(|| stem.to_string())
}

fn question_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The parts of `query`: its quoted phrases first, then its content words.
fn question_parts(query: &str) -> Vec<QuestionPart> {
    let mut phrases = Vec::new();
    let mut bare = String::new();
    let mut quoted = String::new();
    let mut in_quote = false;
    for ch in query.chars().take(1024) {
        if matches!(ch, '"' | '\u{201c}' | '\u{201d}') {
            if in_quote {
                phrases.push(std::mem::take(&mut quoted));
            }
            in_quote = !in_quote;
            bare.push(' ');
            continue;
        }
        if in_quote {
            quoted.push(ch);
        } else {
            bare.push(ch);
        }
    }
    if in_quote {
        bare.push(' ');
        bare.push_str(&quoted);
    }
    let mut parts: Vec<QuestionPart> = Vec::new();
    let mut push = |part: QuestionPart| {
        if parts.len() < QUESTION_PARTS_MAX && !parts.contains(&part) {
            parts.push(part);
        }
    };
    for phrase in phrases {
        let words = question_words(&phrase);
        if !words.is_empty() {
            push(QuestionPart {
                words,
                prefix: false,
            });
        }
    }
    for word in question_words(&bare) {
        if word.chars().count() < 2 || QUESTION_STOPWORDS.contains(&word.as_str()) {
            continue;
        }
        push(match question_stem(&word) {
            Some(stem) => QuestionPart {
                words: vec![stem],
                prefix: true,
            },
            None => QuestionPart {
                words: vec![word],
                prefix: false,
            },
        });
    }
    parts
}

/// Where `part` is in `lowered` (the text, ASCII lower-cased, so its byte
/// offsets are the text's): each place as a byte range, at most 16. A word
/// starts where a letter or digit follows something else; an exact word also
/// ends so.
fn question_part_places(lowered: &str, part: &QuestionPart) -> Vec<(usize, usize)> {
    let bytes = lowered.as_bytes();
    let alnum = |at: usize| bytes.get(at).is_some_and(|b| b.is_ascii_alphanumeric());
    let word_at = |at: usize, word: &str, exact: bool| -> Option<usize> {
        if !lowered.get(at..)?.starts_with(word) || (at > 0 && alnum(at - 1)) {
            return None;
        }
        let end = at + word.len();
        (!exact || !alnum(end)).then_some(end)
    };
    let Some(first) = part.words.first() else {
        return Vec::new();
    };
    let mut places = Vec::new();
    let mut from = 0;
    while let Some(found) = lowered
        .get(from..)
        .and_then(|rest| rest.find(first.as_str()))
    {
        let at = from + found;
        from = at + first.len().max(1);
        let single = part.words.len() == 1;
        let Some(mut end) = word_at(at, first, !(single && part.prefix)) else {
            continue;
        };
        let mut whole = true;
        for word in &part.words[1..] {
            let mut next = end;
            while next < bytes.len() && !alnum(next) {
                next += 1;
            }
            match (next > end).then(|| word_at(next, word, true)).flatten() {
                Some(word_end) => end = word_end,
                None => {
                    whole = false;
                    break;
                }
            }
        }
        if whole {
            places.push((at, end));
            if places.len() == 16 {
                break;
            }
        }
    }
    places
}

/// The passages chosen in one message: its index, how many of the question's
/// parts they hold, and their byte ranges.
struct MessagePassages {
    message: usize,
    held: usize,
    windows: Vec<(usize, usize)>,
}

/// The passages of a transcript's messages that hold the parts of a question
/// (`parts`), in the conversation's order: in each message, the passage that
/// holds the most of them, and a second one where it holds parts the first
/// does not; the messages whose passages hold the most parts, at least two
/// (one for a question of one part), at most [`QUESTION_PASSAGES_MAX`]
/// passages in all. Each passage is one line of at most
/// [`QUESTION_PASSAGE_CHARS`] characters, with the number of its message.
fn question_passages(contents: &[(usize, &str)], parts: &[QuestionPart]) -> Vec<(usize, String)> {
    if parts.is_empty() {
        return Vec::new();
    }
    let needed = parts.len().min(2);
    let mut chosen_by_message: Vec<MessagePassages> = Vec::new();
    for (message, (_, content)) in contents.iter().enumerate() {
        let lowered = content.to_ascii_lowercase();
        let places: Vec<Vec<(usize, usize)>> = parts
            .iter()
            .map(|part| question_part_places(&lowered, part))
            .collect();
        // A message that holds too few parts gives no passage: no window is
        // weighed in it.
        if places.iter().filter(|at| !at.is_empty()).count() < needed {
            continue;
        }
        let window_at = |at: usize| -> (usize, usize) {
            let start = content[..at]
                .char_indices()
                .rev()
                .nth(QUESTION_PASSAGE_LEAD_CHARS - 1)
                .map_or(0, |(index, _)| index);
            let end = content[start..]
                .char_indices()
                .nth(QUESTION_PASSAGE_CHARS)
                .map_or(content.len(), |(index, _)| start + index);
            (start, end)
        };
        let held = |start: usize, end: usize| -> Vec<usize> {
            places
                .iter()
                .enumerate()
                .filter(|(_, at)| at.iter().any(|(s, e)| *s >= start && *e <= end))
                .map(|(part, _)| part)
                .collect()
        };
        let mut windows: Vec<(usize, usize)> = Vec::new();
        let mut covered: Vec<usize> = Vec::new();
        while windows.len() < QUESTION_PASSAGES_PER_MESSAGE {
            let best = places
                .iter()
                .flatten()
                .map(|(at, _)| window_at(*at))
                .filter(|(start, end)| windows.iter().all(|(s, e)| end <= s || start >= e))
                .map(|(start, end)| {
                    let new = held(start, end)
                        .into_iter()
                        .filter(|part| !covered.contains(part))
                        .count();
                    (new, start, end)
                })
                .filter(|(new, _, _)| *new > 0)
                .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
            let Some((_, start, end)) = best else {
                break;
            };
            for part in held(start, end) {
                if !covered.contains(&part) {
                    covered.push(part);
                }
            }
            windows.push((start, end));
        }
        if covered.len() >= needed {
            chosen_by_message.push(MessagePassages {
                message,
                held: covered.len(),
                windows,
            });
        }
    }
    chosen_by_message.sort_by(|a, b| b.held.cmp(&a.held).then(a.message.cmp(&b.message)));
    let mut passages: Vec<(usize, usize, usize)> = Vec::new();
    for MessagePassages {
        message, windows, ..
    } in chosen_by_message
    {
        for (start, end) in windows {
            if passages.len() == QUESTION_PASSAGES_MAX {
                break;
            }
            passages.push((message, start, end));
        }
    }
    passages.sort();
    passages
        .into_iter()
        .map(|(message, start, end)| {
            let (number, content) = contents[message];
            (number, one_line(&content[start..end]))
        })
        .collect()
}

/// A create the server answered with nothing (an empty body, `{}` or null)
/// is not confirmed: a wrong API URL or a proxy can answer 200 to anything,
/// and "created (ID: unknown)" read as saved (#420).
pub(crate) fn ensure_write_answered(result: &Value, what: &str) -> Result<()> {
    let empty = match result {
        Value::Null => true,
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    };
    if empty {
        return Err(Error::Tool(format!(
            "The server answered with nothing (no {what} id), so nothing confirms the \
             {what} was saved. Check CONTEXTSTREAM_API_URL and any proxy in between, and list \
             the {what}s before retrying."
        )));
    }
    Ok(())
}

/// list_nodes lists every node (a superseded one marked "[superseded → id]"):
/// the API has no status filter for nodes, so `status`, which `decisions`
/// takes, did nothing and every value gave the same list (#456). Only `all`,
/// which is what it lists, is taken.
fn list_nodes_status_problem(status: Option<&str>) -> Option<String> {
    let status = status.map(str::trim).filter(|status| !status.is_empty())?;
    if status.eq_ignore_ascii_case("all") {
        return None;
    }
    Some(format!(
        "list_nodes does not filter by status (got status=\"{status}\"): it lists every node \
         and marks a superseded one \"[superseded → <id>]\". For decisions by status use \
         memory(action=\"decisions\", status=\"{status}\"); to list the nodes, leave status out."
    ))
}

/// [`format_collection_page`] of a list read from several workspaces, with the
/// workspaces it could not or did not read: an agent took "No team tasks
/// found." for the whole answer.
fn format_team_page(
    entity_name: &str,
    result: &Value,
    offset: Option<i64>,
    limit: Option<i64>,
) -> String {
    let mut text = format_collection_page(entity_name, result, offset, limit);
    let number = |key: &str| result.get(key).and_then(Value::as_u64).unwrap_or(0);
    let not_read: Vec<&str> = (result.get("workspaces_not_read"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !not_read.is_empty() {
        text = format!(
            "{}\nCould not be read: {}. Their {entity_name} are missing here.",
            text.trim_end(),
            not_read.join(", ")
        );
    }
    let kind = entity_name.trim_start_matches("team ");
    let page = team_fetch_limit(offset, limit)
        .and_then(|limit| u64::try_from(limit).ok())
        .filter(|limit| *limit > 0)
        .or(list_paging(kind).0.map(|size| size as u64))
        .map(|size| size.min(100));
    if page.is_some_and(|page| number("most_rows_of_a_workspace") >= page) {
        text = format!(
            "{}\nEach workspace gave its first {} {kind} at the most. The list of one workspace, with workspace_id and offset, has all of its own.",
            text.trim_end(),
            page.unwrap_or_default()
        );
    }
    let in_part = number("workspaces_read_in_part");
    if in_part > 0 {
        text = format!(
            "{}\nIn {in_part} of the workspaces only the first rows were looked through, so there may be more {kind}.",
            text.trim_end()
        );
    }
    let (total, asked) = (
        number("workspaces_total"),
        number("workspaces_searched") + not_read.len() as u64,
    );
    if total > asked {
        text = format!(
            "{}\nOnly {asked} of your {total} workspaces were read. Pass workspace_id for another one.",
            text.trim_end()
        );
    }
    text
}

/// A page of a list and where it sits, or, for an empty page after the
/// last one, that it is past the end (#452): it said "No docs found. Create
/// one …" for a workspace with 51 docs.
fn format_collection_page(
    entity_name: &str,
    result: &Value,
    offset: Option<i64>,
    limit: Option<i64>,
) -> String {
    let start = offset.unwrap_or(0).max(0);
    let shown = extract_collection_array(result).map_or(0, Vec::len);
    if shown == 0 && start > 0 {
        let total = result
            .get("total")
            .and_then(Value::as_u64)
            .filter(|total| *total > 0);
        return match total {
            Some(total) => format!(
                "Offset {start} is past the end: there are {total} {entity_name}. Pass a smaller offset (offset=0 for the first page)."
            ),
            None if result.get("looked_through").is_some() => format!(
                "No {entity_name} at offset {start}. Pass a smaller offset (offset=0 for the first page)."
            ),
            None => format!(
                "No {entity_name} at offset {start}: the list ends before it. Pass a smaller offset (offset=0 for the first page)."
            ),
        };
    }
    format!(
        "{}{}",
        format_collection(entity_name, result),
        paging_footer(entity_name, result, offset, limit)
    )
}

/// [`format_collection_page`] of a list whose rows are picked by a filter its
/// API lacks: it says so when not all rows were looked through for them.
fn format_filtered_page(
    entity_name: &str,
    result: &Value,
    offset: Option<i64>,
    limit: Option<i64>,
) -> String {
    let text = format_collection_page(entity_name, result, offset, limit);
    match result.get("looked_through").and_then(Value::as_u64) {
        Some(read) => format!(
            "{}\nOnly the first {} {entity_name} of the list were looked through for these, so there may be more.",
            text.trim_end(),
            group_digits(read as usize)
        ),
        None => text,
    }
}

/// The most characters of a doc's body a listing shows.
const DOC_LIST_PREVIEW_CHARS: usize = 200;

/// A doc body with its whitespace collapsed, cut to
/// [`DOC_LIST_PREVIEW_CHARS`] (an ellipsis marks a cut).
fn doc_list_preview(content: &str) -> String {
    let mut collapsed = content
        .split_whitespace()
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1);
    let mut preview: String = collapsed.by_ref().take(DOC_LIST_PREVIEW_CHARS).collect();
    if collapsed.next().is_some() {
        preview.pop();
        preview.truncate(preview.trim_end().len());
        preview.push('…');
    }
    preview
}

/// A listed doc without its body: `content_chars` and a `preview` instead,
/// so a listing does not carry every doc in full (nine docs cost about 25k
/// tokens of structured content). An API asked for `include_content=false`
/// already sends `content: ""` with both; they are kept as they are.
/// `get_doc` reads the body.
fn slim_listed_doc(doc: &mut Value) {
    let Some(obj) = doc
        .as_object_mut()
        .filter(|obj| obj.get("content").is_some_and(Value::is_string))
    else {
        return;
    };
    let Some(Value::String(content)) = obj.remove("content") else {
        return;
    };
    if !obj.contains_key("content_chars") {
        obj.insert(
            "content_chars".to_string(),
            Value::from(content.chars().count()),
        );
    }
    if !obj.contains_key("preview") && !content.is_empty() {
        obj.insert(
            "preview".to_string(),
            Value::String(doc_list_preview(&content)),
        );
    }
}

/// [`slim_listed_doc`] for every doc of a listing, whatever its shape (a bare
/// array, `items`, `docs`, or either under `data`).
fn slim_listed_docs(listing: &mut Value) {
    if let Some(docs) = extract_collection_array_mut(listing) {
        docs.iter_mut().for_each(slim_listed_doc);
    }
}

/// `12,345 characters`: how long a listed doc is.
fn doc_length(doc: &Value) -> Option<String> {
    Some(format!(
        "{} characters",
        group_digits(doc_content_chars(doc)?)
    ))
}

/// What a listed transcript says after its title and id: the client, when it
/// started, how long it is, when somebody last wrote in it, and its session.
fn transcript_facts(item: &Value) -> String {
    let stated = |key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .map(one_line)
            .filter(|value| !value.is_empty())
    };
    let messages = item
        .get("message_count")
        .and_then(Value::as_u64)
        .or_else(|| {
            item.get("messages")
                .and_then(Value::as_array)
                .map(|messages| messages.len() as u64)
        });
    let facts: Vec<String> = [
        stated("client_name"),
        stated("started_at"),
        messages.map(|count| format!("{count} messages")),
        stated("last_exchange_at").map(|at| format!("last {at}")),
        stated("session_id").map(|session| format!("session {session}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if facts.is_empty() {
        return String::new();
    }
    format!(" — {}", facts.join(", "))
}

/// Format a collection of items into a human-readable list with IDs and titles.
/// This allows the AI to see item details (especially IDs) so it can act on them.
/// Each row also says what a reader picks one by: its state, the day it is
/// from, and how long a doc is.
fn format_collection(entity_name: &str, value: &Value) -> String {
    let items = extract_collection_array(value);
    let count = items.map(|a| a.len()).unwrap_or_else(|| {
        value
            .get("total")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .unwrap_or(0)
    });

    if count == 0 {
        let hint = match entity_name {
            "tasks" => " Create one with the create_task action.",
            "todos" => " Create one with the create_todo action.",
            "diagrams" => " Create one with the create_diagram action.",
            "docs" => " Create one with the create_doc action.",
            "transcripts" => " Transcripts are created automatically during sessions.",
            _ => "",
        };
        return format!("No {} found.{}", entity_name, hint);
    }

    let mut text = format!("Found {} {}:\n\n", count, entity_name);

    if let Some(arr) = items {
        for (i, item) in arr.iter().enumerate() {
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("—");
            let title = extract_display_title(item);
            let mut line = format!("{}. **{}** (id: {})", i + 1, title, one_line(id));
            if entity_name == "transcripts" {
                line.push_str(&transcript_facts(item));
                text.push_str(&line);
                text.push('\n');
                continue;
            }
            let own_type = [
                "doc_type",
                "node_type",
                "diagram_type",
                "type",
                "event_type",
            ]
            .into_iter()
            .find_map(|field| item.get(field)?.as_str());
            let priority = item.get("priority").and_then(Value::as_str);
            let item_type = own_type.or(priority);
            let status = item.get("status").and_then(|v| v.as_str());

            // Shared knowledge: an item of a linked workspace names it (#486).
            if let Some(t) = item_type {
                let t = super::linked_workspaces::label_with_workspace(t, item);
                line.push_str(&format!(" [{}]", one_line(&t)));
            } else if let Some(name) = super::linked_workspaces::linked_workspace_name(item) {
                line.push_str(&format!(" [from {}]", one_line(name)));
            }
            // A record another one replaced reads as current otherwise (#415).
            line.push_str(&Standing::of(item).mark());
            let blocked_reason = item
                .get("blocked_reason")
                .and_then(|v| v.as_str())
                .filter(|reason| !reason.trim().is_empty());
            let state = match (status, blocked_reason) {
                (Some(status), Some(reason)) => {
                    Some(format!("{} ({})", one_line(status), one_line(reason)))
                }
                (Some(status), None) => Some(one_line(status)),
                (None, Some(reason)) => Some(format!("({})", one_line(reason))),
                (None, None) => None,
            };
            // A team list holds rows of several workspaces.
            let workspace = item
                .get("workspace_name")
                .and_then(Value::as_str)
                .filter(|_| entity_name.starts_with("team "))
                .map(|name| format!("in {}", one_line(name)));
            let facts: Vec<String> = [
                state,
                priority.filter(|_| own_type.is_some()).map(one_line),
                due_day(item),
                day_of(item),
                entity_name
                    .ends_with("docs")
                    .then(|| doc_length(item))
                    .flatten(),
                workspace,
            ]
            .into_iter()
            .flatten()
            .collect();
            if !facts.is_empty() {
                line.push_str(&format!(" — {}", facts.join(", ")));
            }
            text.push_str(&line);
            text.push('\n');
        }
    }

    text
}

fn extract_primary_object<'a>(value: &'a Value, keys: &[&str]) -> &'a Value {
    let mut current = value;
    // Some API responses may still be wrapped as { data: { ... } }.
    for _ in 0..3 {
        let has_key = keys.iter().any(|key| current.get(key).is_some());
        if has_key {
            return current;
        }

        if let Some(next) = current.get("data") {
            current = next;
        } else {
            break;
        }
    }
    current
}

/// The most doc content one request may carry once JSON-encoded. The API
/// takes at most 2 MiB per request (axum's default body limit, which the doc
/// routes keep), and a create or update sends the whole doc, so this is also
/// the most a doc can hold; the rest of the 2 MiB is room for the other
/// fields (#385).
const DOC_CONTENT_MAX_BYTES: usize = 2_080_000;

/// Refuses doc content the API would turn away with a bare 413, before
/// anything is sent.
fn check_doc_content_size(content: &str) -> Result<()> {
    let encoded = serde_json::to_string(content).map_or(content.len(), |encoded| encoded.len());
    if encoded <= DOC_CONTENT_MAX_BYTES {
        return Ok(());
    }
    Err(Error::Validation(format!(
        "content is {:.1} MB ({} bytes as sent); a doc can hold at most {} bytes (about 2 MB), because each create or update sends the whole doc and the API accepts at most 2 MB per request. Nothing was saved. Split the text into several docs, for example \"<title> (part 1)\" and \"<title> (part 2)\".",
        encoded as f64 / 1_000_000.0,
        group_digits(encoded),
        group_digits(DOC_CONTENT_MAX_BYTES)
    )))
}

/// How much of a doc's content one `get_doc` shows when `max_chars` is not
/// given: about 10k tokens (#384).
const DOC_CONTENT_DEFAULT_CHARS: usize = 40_000;
/// The most `max_chars` may ask for at once.
const DOC_CONTENT_MAX_CHARS: usize = 200_000;

/// The part of a doc's content one `get_doc` shows, in characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DocWindow {
    requested: usize,
    start: usize,
    end: usize,
    total: usize,
}

impl DocWindow {
    fn new(content: &str, offset: Option<i64>, max_chars: Option<i64>) -> Self {
        let total = content.chars().count();
        let requested = usize::try_from(offset.unwrap_or(0).max(0)).unwrap_or(usize::MAX);
        let size = max_chars
            .filter(|size| *size > 0)
            .and_then(|size| usize::try_from(size).ok())
            .map_or(DOC_CONTENT_DEFAULT_CHARS, |size| {
                size.min(DOC_CONTENT_MAX_CHARS)
            });
        let start = requested.min(total);
        Self {
            requested,
            start,
            end: start.saturating_add(size).min(total),
            total,
        }
    }

    fn is_whole(&self) -> bool {
        self.start == 0 && self.end == self.total
    }

    fn slice<'a>(&self, content: &'a str) -> &'a str {
        let byte_at = |chars: usize| {
            content
                .char_indices()
                .nth(chars)
                .map_or(content.len(), |(at, _)| at)
        };
        &content[byte_at(self.start)..byte_at(self.end)]
    }

    /// What was left out and how to read on; `None` when all of it shows.
    /// `doc_id` names the doc when the answer is another action's than
    /// `get_doc`: the caller cannot just pass an offset then.
    fn note(&self, doc_id: Option<&str>) -> Option<String> {
        if self.is_whole() {
            return None;
        }
        if self.requested >= self.total {
            return Some(format!(
                "[OUTPUT_BUDGET] offset={} is past the end: the content has {} characters.",
                self.requested,
                group_digits(self.total)
            ));
        }
        let range = format!(
            "Showing characters {}–{} of {}",
            group_digits(self.start),
            group_digits(self.end),
            group_digits(self.total)
        );
        if self.end == self.total {
            return Some(format!("[OUTPUT_BUDGET] {range} (the end)."));
        }
        if let Some(id) = doc_id {
            return Some(format!(
                "[OUTPUT_BUDGET] {range}. memory(action=\"get_doc\", doc_id=\"{}\", offset={}) returns the next part.",
                one_line(id),
                self.end
            ));
        }
        Some(format!(
            "[OUTPUT_BUDGET] {range}. Pass offset={} for the next part (max_chars sets how many, up to {}), or use memory(action=\"search\") to find the part you need.",
            self.end,
            group_digits(DOC_CONTENT_MAX_CHARS)
        ))
    }
}

/// 600007 -> "600,007".
fn group_digits(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// The object in a response that holds `key` (top level, or under one or two
/// `data` wrappers).
fn object_holding_mut<'a>(
    value: &'a mut Value,
    key: &str,
) -> Option<&'a mut serde_json::Map<String, Value>> {
    if value.get(key).is_some() {
        return value.as_object_mut();
    }
    let data = value.get_mut("data")?;
    if data.get(key).is_some() {
        return data.as_object_mut();
    }
    data.get_mut("data").and_then(Value::as_object_mut)
}

/// A doc's detail is read by id (`GET /docs/{id}`), whose answer does not say the doc came from
/// a linked workspace. When the list row it was resolved from says so, the detail takes the
/// row's label and shows where the doc came from too (#486).
fn carry_linked_label(detail: &mut Value, rows: &[Value], id: Uuid) {
    let id = id.to_string();
    let Some(row) = rows
        .iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(id.as_str()))
        .filter(|row| super::linked_workspaces::is_linked(row))
    else {
        return;
    };
    let Some(path) = ["", "/data", "/data/data"]
        .into_iter()
        .find(|path| detail.pointer(path).and_then(|doc| doc.get("id")).is_some())
    else {
        return;
    };
    let Some(doc) = detail.pointer_mut(path).and_then(Value::as_object_mut) else {
        return;
    };
    for key in ["linked", "workspace_name", "workspace_id"] {
        if let Some(value) = row.get(key) {
            doc.insert(key.to_string(), value.clone());
        }
    }
}

/// A doc as `get_doc` shows it: the header and at most one window of the
/// content (#384). The structured copy gets the same window, with where it
/// sits in the whole, so neither copy carries a large doc in full.
fn show_doc(value: &mut Value, offset: Option<i64>, max_chars: Option<i64>) -> String {
    show_doc_part(value, offset, max_chars, false)
}

/// [`show_doc`], for `get_doc` or, with `names_the_call`, for another answer
/// that shows a doc: what was cut then names the `get_doc` that reads on.
fn show_doc_part(
    value: &mut Value,
    offset: Option<i64>,
    max_chars: Option<i64>,
    names_the_call: bool,
) -> String {
    let doc = extract_primary_object(value, &["id", "title", "content"]);
    let doc_id = doc
        .get("id")
        .and_then(Value::as_str)
        .filter(|_| names_the_call)
        .map(str::to_string);
    let content = doc
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let window = DocWindow::new(&content, offset, max_chars);
    if window.is_whole() {
        return format_doc_detail(value);
    }
    let shown = window.slice(&content);
    if let Some(doc) = object_holding_mut(value, "content") {
        doc.insert("content".to_string(), Value::String(shown.to_string()));
        doc.insert(
            "content_window".to_string(),
            serde_json::json!({
                "offset": window.start,
                "chars": window.end - window.start,
                "total_chars": window.total,
                "next_offset": (window.end < window.total).then_some(window.end),
            }),
        );
    }
    let mut text = format_doc_detail(value);
    if let Some(note) = window.note(doc_id.as_deref()) {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    text
}

fn format_doc_detail(value: &Value) -> String {
    let doc = extract_primary_object(value, &["id", "title", "content"]);
    let id = doc.get("id").and_then(|v| v.as_str()).unwrap_or("—");
    let title = doc
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Untitled");
    let doc_type = doc.get("doc_type").and_then(|v| v.as_str()).unwrap_or("—");
    let created_at = doc
        .get("created_at")
        .and_then(|v| v.as_str())
        .unwrap_or("—");
    let updated_at = doc
        .get("updated_at")
        .and_then(|v| v.as_str())
        .unwrap_or("—");
    let content = doc
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let mut text = format!(
        "**{}**\nID: {}\nType: {}",
        one_line(title),
        one_line(id),
        one_line(doc_type)
    );
    // Shared knowledge: a doc read from a linked workspace says so (#486).
    if let Some(name) = super::linked_workspaces::linked_workspace_name(doc) {
        text.push_str(&format!(
            "\nFrom: {} (a linked workspace; read only)",
            one_line(name)
        ));
    }
    if created_at != "—" {
        text.push_str(&format!("\nCreated: {}", created_at));
    }
    if updated_at != "—" {
        text.push_str(&format!("\nUpdated: {}", updated_at));
    }

    text.push_str("\n\n");
    if content.is_empty() {
        text.push_str("Content is empty.");
    } else {
        text.push_str(&quoted_body(content));
    }

    text
}

/// Whether `line`, without the marks of a list or a heading, begins with
/// `words`: `- Go — rejected: …` with "Go", `Google …` not.
fn line_begins_with(line: &str, words: &str) -> bool {
    line.trim_start_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, '-' | '*' | '+' | '#' | '>' | '•' | '"' | '`')
    })
    .strip_prefix(words)
    .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
}

/// Whether `text` says `words` already: a line of it begins with them, or,
/// when they are a sentence, they stand anywhere in it. A short name inside a
/// text is no option listed there.
fn says(text: &str, words: &str) -> bool {
    const SENTENCE_CHARS: usize = 30;
    text.lines().any(|line| line_begins_with(line, words))
        || (words.chars().count() >= SENTENCE_CHARS && text.contains(words))
}

/// What an import of `sent` events did. The API answers with the events it
/// saved and leaves out one it could not save.
fn imported_events_text(result: &Value, sent: usize) -> String {
    const IDS_NAMED: usize = 50;
    let Some(saved) = extract_collection_array(result) else {
        return format!("Imported {sent} events.\nProgress: completed.");
    };
    let mut text = if saved.len() < sent {
        format!(
            "Imported {} of {sent} events; {} could not be saved. Compare the ids below with what you sent, and send the missing ones again.",
            saved.len(),
            sent - saved.len()
        )
    } else {
        format!("Imported {sent} events.")
    };
    let ids: Vec<String> = saved
        .iter()
        .filter_map(|event| {
            let id = one_line(event.get("id")?.as_str()?);
            let title = event.get("title").and_then(Value::as_str).map(one_line);
            Some(match title.filter(|title| !title.is_empty()) {
                Some(title) => format!("\n- {id} {}", cut_line(&title, 120)),
                None => format!("\n- {id}"),
            })
        })
        .collect();
    text.extend(ids.iter().take(IDS_NAMED).map(String::as_str));
    if ids.len() > IDS_NAMED {
        text.push_str(&format!("\n… and {} more", ids.len() - IDS_NAMED));
    }
    text.push_str("\nProgress: completed.");
    text
}

/// Why a decision was made and what was turned down for it. A record keeps
/// that beside its text, and some repeat it there.
struct DecisionReason<'a> {
    why: Option<&'a str>,
    /// Each option, and why it was rejected.
    turned_down: Vec<(&'a str, Option<&'a str>)>,
}

impl<'a> DecisionReason<'a> {
    fn of(record: &'a Value) -> Self {
        let said = |text: &'a Value| text.as_str().map(str::trim).filter(|text| !text.is_empty());
        let decision = ["/metadata/decision", "/context/decision", "/structured"]
            .into_iter()
            .filter_map(|place| record.pointer(place))
            .find(|decision| decision.is_object());
        let field = |name: &str| decision.and_then(|decision| decision.get(name));
        let options = field("alternatives").and_then(Value::as_array);
        Self {
            why: field("rationale").and_then(said),
            turned_down: options
                .into_iter()
                .flatten()
                .filter_map(|option| match option {
                    Value::Object(option) => Some((
                        option.get("option").and_then(said)?,
                        option.get("rejected_reason").and_then(said),
                    )),
                    option => Some((said(option)?, None)),
                })
                .collect(),
        }
    }

    /// What of it `text`, the record's own, does not say.
    fn beyond(&self, text: &str) -> String {
        let mut beyond = String::new();
        if let Some(why) = self.why.filter(|why| !says(text, why)) {
            beyond.push_str(&format!("\n\nWhy: {}", quoted_body(why)));
        }
        let mut heading = "\n\nTurned down:";
        for (option, reason) in &self.turned_down {
            // An option and why it was rejected stand on one line of a list.
            let reason = reason.filter(|reason| {
                !says(text, reason)
                    && !text
                        .lines()
                        .any(|line| line_begins_with(line, option) && line.contains(reason))
            });
            if reason.is_none() && says(text, option) {
                continue;
            }
            beyond.push_str(&format!("{heading}\n- {}", one_line(option)));
            heading = "";
            if let Some(reason) = reason {
                beyond.push_str(&format!(" — rejected: {}", one_line(reason)));
            }
        }
        beyond
    }
}

/// What became of a record since it was written: replaced by another one,
/// withdrawn, or disputed. A node says so in its `context` and an event in
/// its `metadata`; a reader that is not told takes the record for current.
#[derive(Debug, Default, PartialEq)]
struct Standing {
    /// The record that replaced it, when the reader may open that one.
    replaced_by: Option<String>,
    /// Replaced, whether or not it says by which record.
    replaced: bool,
    withdrawn: bool,
    disputed: bool,
    verified: bool,
    reason: Option<String>,
    /// Since when it is replaced or withdrawn, when it says.
    since: Option<String>,
    valid_until: Option<String>,
}

impl Standing {
    fn of(record: &Value) -> Self {
        let holders = || {
            [
                Some(record),
                record.get("context"),
                record.get("metadata"),
                record.pointer("/metadata/context"),
            ]
            .into_iter()
            .flatten()
        };
        let text = |key: &str| {
            holders().find_map(|holder| {
                Some(one_line(holder.get(key)?.as_str()?)).filter(|text| !text.is_empty())
            })
        };
        let holds = |key: &str| {
            holders().any(|holder| holder.get(key).and_then(Value::as_bool) == Some(true))
        };
        let review = text("review_status").unwrap_or_default();
        let replaced_by = text("superseded_by");
        let replaced = replaced_by.is_some() || holds("has_replacement");
        Self {
            withdrawn: !replaced
                && (review == "superseded"
                    || review == "invalidated"
                    || holds("invalidated")
                    || text("invalidated_reason").is_some()),
            disputed: review == "disputed",
            verified: review == "verified",
            reason: text("superseded_reason").or_else(|| text("invalidated_reason")),
            since: text("superseded_at").or_else(|| text("invalidated_at")),
            valid_until: text("valid_until"),
            replaced_by,
            replaced,
        }
    }

    /// The mark of a row in a list, with the space before it.
    fn mark(&self) -> String {
        match &self.replaced_by {
            Some(successor) => format!(" [superseded → {successor}]"),
            None if self.replaced => " [superseded]".to_string(),
            None if self.withdrawn => " [withdrawn]".to_string(),
            None if self.disputed => " [disputed]".to_string(),
            None => String::new(),
        }
    }

    /// The lines under a record's title, each with the line feed before it.
    fn lines(&self) -> String {
        let mut lines = String::new();
        let mut state = match &self.replaced_by {
            Some(successor) => format!("Superseded by: {successor}"),
            None if self.replaced => "Superseded: a newer record replaced this one.".to_string(),
            None if self.withdrawn => "Withdrawn: this no longer holds.".to_string(),
            None => String::new(),
        };
        if !state.is_empty() {
            let facts: Vec<String> = [
                self.since.as_deref().and_then(day).map(str::to_string),
                self.reason
                    .as_ref()
                    .map(|reason| format!("reason: {reason}")),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !facts.is_empty() {
                state.push_str(&format!(" ({})", facts.join("; ")));
            }
            lines.push_str(&format!("\n{state}"));
        }
        if self.disputed {
            lines.push_str("\nDisputed: somebody marked this as in doubt.");
        }
        if self.verified && state.is_empty() {
            lines.push_str("\nVerified: somebody confirmed that this holds.");
        }
        if let Some(until) = &self.valid_until {
            lines.push_str(&format!("\nValid until: {until}"));
        }
        lines
    }
}

/// A node as get_node shows it: type, title and id, then what changes its
/// meaning (superseded, tags, last update), its content (#396) and, of a
/// decision, why it was made.
fn format_node_detail(value: &Value) -> String {
    let node = extract_primary_object(value, &["id", "node_type", "summary"]);
    let text_of = |key: &str| {
        node.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let title = text_of("title")
        .or_else(|| text_of("summary"))
        .unwrap_or("Untitled");
    let mut text = format!(
        "[{}] {}\nID: {}",
        one_line(
            text_of("node_type")
                .or_else(|| text_of("type"))
                .unwrap_or("unknown")
        ),
        one_line(title),
        one_line(text_of("id").unwrap_or("unknown"))
    );
    text.push_str(&Standing::of(node).lines());
    let tags: Vec<&str> = node
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| tags.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !tags.is_empty() {
        text.push_str(&format!("\nTags: {}", one_line(&tags.join(", "))));
    }
    if let Some(updated) = text_of("updated_at") {
        text.push_str(&format!("\nUpdated: {updated}"));
    }
    let content = text_of("details").or_else(|| text_of("content"));
    let reason = DecisionReason::of(node).beyond(content.unwrap_or(title));
    match content {
        Some(content) if content != title => {
            text.push_str("\n\n");
            text.push_str(&quoted_body(content));
        }
        None if reason.is_empty() => text.push_str("\n\nThe node has no content beyond its title."),
        _ => {}
    }
    text.push_str(&reason);
    text
}

/// A document's update: which document, what was done, and its length now.
fn updated_doc_text(
    id: Uuid,
    result: &Value,
    applied_ops: Option<usize>,
    length: Option<usize>,
) -> String {
    let doc = extract_primary_object(result, &["id", "title"]);
    let title = doc
        .get("title")
        .and_then(Value::as_str)
        .map(one_line)
        .filter(|title| !title.is_empty());
    let edits = applied_ops.map(|count| match count {
        1 => "1 edit applied".to_string(),
        count => format!("{count} edits applied"),
    });
    let length = length.map(|length| format!("{} characters now", group_digits(length)));
    let facts: Vec<String> = [edits, length].into_iter().flatten().collect();
    let mut text = format!("Doc updated: {id}");
    if let Some(title) = title {
        text.push_str(&format!(" — {title}"));
    }
    if !facts.is_empty() {
        text.push_str(&format!(" ({})", facts.join(", ")));
    }
    text.push_str(".\nProgress: completed.");
    text
}

/// A diagram as get_diagram shows it: title, type and id, then its Mermaid
/// source in a code block (#396).
fn format_diagram_detail(value: &Value) -> String {
    let diagram = extract_primary_object(value, &["id", "title", "content"]);
    let text_of = |key: &str| {
        diagram
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let mut text = format!(
        "**{}** ({})\nID: {}",
        text_of("title").unwrap_or("Untitled"),
        text_of("diagram_type").unwrap_or("diagram"),
        text_of("id").unwrap_or("unknown")
    );
    if let Some(updated) = text_of("updated_at") {
        text.push_str(&format!("\nUpdated: {updated}"));
    }
    match text_of("content") {
        Some(source) => text.push_str(&format!("\n\n```mermaid\n{source}\n```")),
        None => text.push_str("\n\nThe diagram has no source."),
    }
    text
}

/// The memory timeline as text (#407): one line per day, newest first, as
/// many days as `limit` asks for. The API labels days "Oct 01" with no year
/// and returns them in label order, so they are put in date order here.
fn format_memory_timeline(value: &Value, limit: Option<i64>) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let items = value
        .as_array()
        .or_else(|| value.get("items").and_then(Value::as_array))
        .map(Vec::as_slice)
        .unwrap_or_default();
    if items.is_empty() {
        return "No memory activity in the timeline.".to_string();
    }
    let month_day = |item: &Value| {
        let label = item.get("date").and_then(Value::as_str).unwrap_or("");
        let (month, day) = label.split_once(' ').unwrap_or((label, ""));
        (
            MONTHS.iter().position(|name| *name == month).unwrap_or(0),
            day.trim().parse::<u32>().unwrap_or(0),
        )
    };
    let wraps_year = items.iter().any(|item| month_day(item).0 == 11)
        && items.iter().any(|item| month_day(item).0 == 0);
    let mut days: Vec<&Value> = items.iter().collect();
    days.sort_by_key(|item| {
        let (month, day) = month_day(item);
        let month = if wraps_year && month < 6 {
            month + 12
        } else {
            month
        };
        std::cmp::Reverse((month, day))
    });
    let shown = limit.map_or(days.len(), |limit| (limit.max(1) as usize).min(days.len()));
    let count =
        |item: &Value, key: &str| item.get(key).and_then(Value::as_u64).unwrap_or(0) as usize;
    let mut text = format!(
        "Memory timeline, newest first ({shown} of {} days):",
        days.len()
    );
    for item in days.iter().take(shown) {
        text.push_str(&format!(
            "\n- {}: {} events, {} nodes",
            item.get("date").and_then(Value::as_str).unwrap_or("?"),
            group_digits(count(item, "events")),
            group_digits(count(item, "nodes"))
        ));
    }
    if shown < days.len() {
        text.push_str("\nPass limit for more days.");
    }
    text
}

/// The memory summary as text (#407): totals, decisions and facts, the last
/// activity, and the most frequent event types.
pub(crate) fn format_memory_summary(value: &Value) -> String {
    let number = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| value.get(*key).and_then(Value::as_u64))
            .map(|count| group_digits(count as usize))
    };
    let mut text = format!(
        "Memory summary: {} events, {} nodes ({} decisions, {} facts).",
        number(&["events_total", "events"]).unwrap_or_else(|| "?".to_string()),
        number(&["nodes_total", "nodes"]).unwrap_or_else(|| "?".to_string()),
        number(&["decisions_total", "decisions"]).unwrap_or_else(|| "?".to_string()),
        number(&["facts_total", "facts"]).unwrap_or_else(|| "?".to_string()),
    );
    if let Some(last) = value
        .get("last_activity_total")
        .or_else(|| value.get("last_activity"))
        .and_then(Value::as_str)
    {
        text.push_str(&format!(" Last activity: {last}."));
    }
    if let Some(days) = value.get("retention_days").and_then(Value::as_u64) {
        text.push_str(&format!(" Retention: {days} days."));
    }
    if let Some(types) = value
        .get("event_type_counts_total")
        .or_else(|| value.get("event_type_counts"))
        .and_then(Value::as_object)
    {
        let mut counts: Vec<(&String, u64)> = types
            .iter()
            .filter_map(|(name, count)| count.as_u64().map(|count| (name, count)))
            .collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        if !counts.is_empty() {
            let top: Vec<String> = counts
                .iter()
                .take(8)
                .map(|(name, count)| format!("{name} {}", group_digits(*count as usize)))
                .collect();
            text.push_str(&format!("\nTop event types: {}.", top.join(", ")));
        }
    }
    text
}

fn format_event_detail(value: &Value) -> String {
    let event = extract_primary_object(value, &["id", "title", "content"]);
    let id = event.get("id").and_then(|v| v.as_str()).unwrap_or("—");
    let title = event
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("(no title)");
    let event_type = event
        .get("event_type")
        .or_else(|| event.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("—");
    let occurred_at = event
        .get("occurred_at")
        .or_else(|| event.get("created_at"))
        .and_then(|v| v.as_str());
    let updated_at = event.get("updated_at").and_then(|v| v.as_str());
    let tags = event
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty());
    let content = event
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let mut text = format!(
        "**{}**\nID: {}\nType: {}",
        one_line(title),
        one_line(id),
        one_line(event_type)
    );
    // The type the caller asked for, when the store keeps it under another
    // (bug as ticket, implementation as manual_note, …) (#410).
    if let Some(original) = event
        .get("metadata")
        .and_then(|metadata| metadata.get("original_type"))
        .and_then(|v| v.as_str())
        .filter(|original| {
            !original.is_empty() && *original != event_type && *original != "uncategorized"
        })
    {
        text.push_str(&format!(" (captured as {})", one_line(original)));
    }
    text.push_str(&Standing::of(event).lines());
    if let Some(ts) = occurred_at {
        text.push_str(&format!("\nOccurred: {}", ts));
    }
    if let Some(ts) = updated_at {
        text.push_str(&format!("\nUpdated: {}", ts));
    }
    if let Some(t) = tags {
        text.push_str(&format!("\nTags: {}", one_line(&t)));
    }
    text.push_str("\n\n");
    if content.is_empty() {
        text.push_str("Content is empty.");
    } else {
        text.push_str(&quoted_body(content));
    }
    text.push_str(&DecisionReason::of(event).beyond(content));
    text
}

fn format_task_detail(value: &Value) -> String {
    let task = extract_primary_object(value, &["id", "title", "description", "content"]);
    let id = task.get("id").and_then(|v| v.as_str()).unwrap_or("—");
    let title = task
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("(no title)");
    let metadata = task.get("metadata");
    let pick = |key: &str| -> Option<String> {
        task.get(key)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                metadata
                    .and_then(|m| m.get(key))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
    };
    let task_status = pick("task_status")
        .or_else(|| pick("status"))
        .unwrap_or_else(|| "—".to_string());
    let priority = pick("priority").unwrap_or_else(|| "—".to_string());
    let plan_id = task
        .get("plan_id")
        .or_else(|| task.get("parent_event_id"))
        .and_then(|v| v.as_str());
    let plan_step_id = pick("plan_step_id");
    let created_at = task.get("created_at").and_then(|v| v.as_str());
    let started_at = pick("started_at");
    let completed_at = pick("completed_at");
    let description = task
        .get("description")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            metadata
                .and_then(|m| m.get("description"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .or_else(|| {
            task.get("content")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let description = description.trim();

    let mut text = format!(
        "**{}**\nID: {}\nStatus: {}\nPriority: {}",
        one_line(title),
        one_line(id),
        one_line(&task_status),
        one_line(&priority)
    );
    if let Some(pid) = plan_id {
        text.push_str(&format!("\nPlan: {}", pid));
    }
    if let Some(step) = plan_step_id {
        text.push_str(&format!("\nPlan step: {}", step));
    }
    if let Some(due) = pick("due_at") {
        text.push_str(&format!("\nDue: {}", one_line(&due)));
    }
    if let Some(ts) = created_at {
        text.push_str(&format!("\nCreated: {}", ts));
    }
    if let Some(ts) = started_at {
        text.push_str(&format!("\nStarted: {}", ts));
    }
    if let Some(ts) = completed_at {
        text.push_str(&format!("\nCompleted: {}", ts));
    }
    // Why a task is blocked, when it says (#413).
    if let Some(reason) = pick("blocked_reason").filter(|reason| !reason.trim().is_empty()) {
        text.push_str(&format!("\nBlocked: {}", one_line(&reason)));
    }
    let field = |key: &str| {
        task.get(key)
            .or_else(|| metadata.and_then(|metadata| metadata.get(key)))
            .filter(|value| !value.is_null())
    };
    let tags: Vec<String> = field("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(one_line)
        .collect();
    if !tags.is_empty() {
        text.push_str(&format!("\nTags: {}", tags.join(", ")));
    }
    if let Some(order) = field("order").and_then(Value::as_i64) {
        text.push_str(&format!("\nOrder: {order}"));
    }
    let files: Vec<String> = field("code_refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|reference| {
            let path = reference
                .as_str()
                .or_else(|| reference.get("file_path")?.as_str())?;
            let symbol = reference.get("symbol_name").and_then(Value::as_str);
            Some(match symbol {
                Some(symbol) => format!("{} ({})", one_line(path), one_line(symbol)),
                None => one_line(path),
            })
        })
        .collect();
    if !files.is_empty() {
        text.push_str(&format!("\nFiles: {}", files.join(", ")));
    }
    text.push_str("\n\n");
    if description.is_empty() {
        text.push_str("Description is empty.");
    } else {
        text.push_str(&quoted_body(description));
    }
    // A task may have a longer text beside its description. Some repeat the
    // title and the description in it.
    if let Some(content) = task
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|content| {
            let content = one_line(content);
            let (title, description) = (one_line(title), one_line(description));
            !content.is_empty()
                && content != title
                && content != description
                && content != format!("{title} {description}")
        })
    {
        text.push_str(&format!("\n\nContent:\n{}", quoted_body(content)));
    }
    text
}

fn format_todo_detail(value: &Value) -> String {
    let todo = extract_primary_object(value, &["id", "title", "content"]);
    let id = todo.get("id").and_then(|v| v.as_str()).unwrap_or("—");
    let title = todo
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("(no title)");
    let status = todo
        .get("status")
        .or_else(|| todo.get("todo_status"))
        .and_then(|v| v.as_str())
        .unwrap_or("—");
    let priority = todo
        .get("priority")
        .or_else(|| todo.get("todo_priority"))
        .and_then(|v| v.as_str())
        .unwrap_or("—");
    let due_at = todo.get("due_at").and_then(|v| v.as_str());
    let created_at = todo.get("created_at").and_then(|v| v.as_str());
    let completed_at = todo.get("completed_at").and_then(|v| v.as_str());
    let content = todo
        .get("description")
        .or_else(|| todo.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let mut text = format!(
        "**{}**\nID: {}\nStatus: {}\nPriority: {}",
        one_line(title),
        one_line(id),
        one_line(status),
        one_line(priority)
    );
    if let Some(ts) = due_at {
        text.push_str(&format!("\nDue: {}", ts));
    }
    if let Some(ts) = created_at {
        text.push_str(&format!("\nCreated: {}", ts));
    }
    if let Some(ts) = completed_at {
        text.push_str(&format!("\nCompleted: {}", ts));
    }
    text.push_str("\n\n");
    if content.is_empty() {
        text.push_str("Content is empty.");
    } else {
        text.push_str(&quoted_body(content));
    }
    text
}

/// How many messages one `get_transcript` shows when `limit` is not given.
const TRANSCRIPT_MESSAGES_DEFAULT: usize = 40;
/// The most messages `limit` may ask for at once.
const TRANSCRIPT_MESSAGES_MAX: usize = 500;
/// How much of its messages' text one `get_transcript` shows when `max_chars`
/// is not given: 800 characters of each of forty messages, or all of a long
/// one asked for alone.
const TRANSCRIPT_TEXT_DEFAULT_CHARS: usize = 32_000;
/// Each message shown shows at least this much of itself.
const TRANSCRIPT_MESSAGE_LEAST_CHARS: usize = 200;

/// A transcript as `get_transcript` shows it: `limit` messages from `offset`
/// on, with `max_chars` characters of them in all. A message takes at most an
/// equal share of what the ones before it left, so short messages leave more
/// to the long ones. The structured copy gets the same part: 223 messages came
/// to 414 KB, which no client shows, while the text ended after forty of them
/// with no way to the rest.
fn show_transcript(
    value: &mut Value,
    offset: Option<i64>,
    limit: Option<i64>,
    max_chars: Option<i64>,
) -> String {
    let asked = |given: Option<i64>, default: usize, most: usize| {
        given
            .filter(|given| *given > 0)
            .and_then(|given| usize::try_from(given).ok())
            .map_or(default, |given| given.min(most))
    };
    let offset = usize::try_from(offset.unwrap_or(0).max(0)).unwrap_or(usize::MAX);
    let limit = asked(limit, TRANSCRIPT_MESSAGES_DEFAULT, TRANSCRIPT_MESSAGES_MAX);
    let room = asked(
        max_chars,
        TRANSCRIPT_TEXT_DEFAULT_CHARS,
        DOC_CONTENT_MAX_CHARS,
    );
    let mut text = transcript_header(value);
    let Some(transcript) = object_holding_mut(value, "messages") else {
        return text;
    };
    let Some(Value::Array(messages)) = transcript.get_mut("messages") else {
        return text;
    };
    let total = messages.len();
    text.push_str(&format!("\nMessages: {}", group_digits(total)));
    if let Some(summary) = transcript
        .get("summary")
        .and_then(Value::as_str)
        .filter(|summary| !summary.trim().is_empty())
    {
        text.push_str(&format!("\n\nSummary: {}", quoted_body(summary.trim())));
    }
    let Some(Value::Array(messages)) = transcript.get_mut("messages") else {
        return text;
    };
    if offset >= total {
        messages.clear();
        if total > 0 {
            text.push_str(&format!(
                "\n\nOffset {offset} is past the end: the transcript has {} messages.",
                group_digits(total)
            ));
        }
        transcript.insert(
            "messages_window".to_string(),
            serde_json::json!({
                "offset": offset,
                "messages": 0,
                "total_messages": total,
                "next_offset": null,
            }),
        );
        return text;
    }
    let end = offset.saturating_add(limit).min(total);
    messages.truncate(end);
    messages.drain(..offset);
    text.push_str("\n\n--- Messages ---");
    let mut cut_any = false;
    let shown = messages.len();
    let mut shares = Shares::new(room, shown, TRANSCRIPT_MESSAGE_LEAST_CHARS, room);
    for (at, message) in messages.iter_mut().enumerate() {
        let stated = |key: &str| message.get(key).and_then(Value::as_str);
        let role = one_line(stated("role").unwrap_or("?"));
        // To the minute: `2026-12-02T11:49:46Z` as `2026-12-02 11:49`.
        let when = stated("timestamp")
            .filter(|at| day(at).is_some())
            .and_then(|at| at.get(..16))
            .map(|at| format!(" ({})", one_line(&at.replace('T', " "))))
            .unwrap_or_default();
        let body = stated("content").unwrap_or_default();
        let part = TextPart::of(body, 0, shares.next());
        shares.took(part.end);
        text.push_str(&format!("\n\n[{}] {role}{when}: ", offset + at + 1));
        text.push_str(match part.text.as_str() {
            "" => "(empty)",
            shown => shown,
        });
        if part.is_whole() {
            continue;
        }
        cut_any = true;
        text.push_str(&format!(
            "… [{} of {} characters]",
            group_digits(part.end),
            group_digits(part.total)
        ));
        let kept: String = body.chars().take(part.end).collect();
        if let Some(message) = message.as_object_mut() {
            message.insert("content".into(), kept.into());
            message.insert("content_chars".into(), part.total.into());
        }
    }
    let mut notes = Vec::new();
    if offset > 0 || end < total {
        let mut note = format!(
            "Showing messages {}–{} of {}.",
            group_digits(offset + 1),
            group_digits(end),
            group_digits(total)
        );
        if end < total {
            note.push_str(&format!(" Pass offset={end} for the next ones."));
        }
        notes.push(note);
    }
    if cut_any {
        notes.push(if shown == 1 && room >= DOC_CONTENT_MAX_CHARS {
            format!(
                "That is the most one answer holds of a message ({} characters).",
                group_digits(DOC_CONTENT_MAX_CHARS)
            )
        } else if shown == 1 {
            format!(
                "max_chars shows more of the message (up to {}).",
                group_digits(DOC_CONTENT_MAX_CHARS)
            )
        } else {
            "A cut message shows whole with limit=1 and offset=<its number less one>.".to_string()
        });
    }
    if !notes.is_empty() {
        text.push_str(&format!("\n\n[OUTPUT_BUDGET] {}", notes.join(" ")));
    }
    transcript.insert(
        "messages_window".to_string(),
        serde_json::json!({
            "offset": offset,
            "messages": shown,
            "total_messages": total,
            "next_offset": (end < total).then_some(end),
        }),
    );
    text
}

/// What a transcript says of itself above its messages.
fn transcript_header(value: &Value) -> String {
    let transcript = extract_primary_object(value, &["id", "messages", "session_id"]);
    let stated = |key: &str| {
        transcript
            .get(key)
            .and_then(Value::as_str)
            .map(one_line)
            .filter(|value| !value.is_empty())
    };
    let mut text = format!(
        "**{}**\nID: {}",
        stated("title").unwrap_or_else(|| "(no title)".to_string()),
        stated("id").unwrap_or_else(|| "—".to_string())
    );
    for (label, key) in [
        ("Session", "session_id"),
        ("Client", "client_name"),
        ("Started", "started_at"),
        ("Last exchange", "last_exchange_at"),
        ("Ended", "ended_at"),
    ] {
        if let Some(value) = stated(key) {
            text.push_str(&format!("\n{label}: {value}"));
        }
    }
    text
}

fn normalize_lookup_text(input: &str) -> String {
    let cleaned = input
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How one kind of memory record is referenced: its noun, the argument that
/// carries the reference, and the fields that hold its title (the first
/// non-empty one wins). A record is never matched on its body or its type.
struct MemoryRecord {
    kind: RecordKind<'static>,
    id_param: &'static str,
    title_fields: &'static [&'static str],
}

impl MemoryRecord {
    /// The call that lists this kind's ids.
    fn listing(&self) -> String {
        format!("memory(action=\"list_{}\")", self.kind.plural)
    }

    /// What a reference that names no record says: which argument it was in,
    /// that the same call gets the same answer, and where the ids are.
    fn names_nothing(&self, reference: &str, other_kinds: lookup::OtherKinds<'_>) -> Error {
        Error::refused(
            ValidationReason::ReferenceNotFound,
            lookup::not_found_message(
                self.kind,
                self.id_param,
                &self.listing(),
                reference,
                other_kinds,
            ),
        )
    }

    /// The API's 404 for an API call on this record's `id`, said the way a
    /// title that names nothing is. An id the listing did not hold goes to the
    /// API as given, and its 404 alone ("Not found: Content not found") told
    /// the agent neither which argument nor how to find the ids (2026-11-03).
    fn unknown_id(&self, id: Uuid, error: Error) -> Error {
        match error {
            Error::Http { status: 404, .. } => {
                self.names_nothing(&id.to_string(), lookup::OtherKinds::Unchecked)
            }
            other => other,
        }
    }

    /// [`Self::unknown_id`] after [`MemoryTool::read_elsewhere`] found the id
    /// under no other kind: sending the agent to those kinds' getters would
    /// only start another loop.
    fn unknown_id_after_probe(&self, id: Uuid, error: Error) -> Error {
        match error {
            Error::Http { status: 404, .. } => {
                self.names_nothing(&id.to_string(), lookup::OtherKinds::Checked(PROBED_KINDS))
            }
            other => other,
        }
    }
}

/// The kinds [`MemoryTool::read_elsewhere`] looks an id up as.
const PROBED_KINDS: &str = "task, todo, doc, node, event, coordination item or notice";

const NODE: MemoryRecord = MemoryRecord {
    kind: RecordKind::new("node", "nodes"),
    id_param: "node_id",
    title_fields: &["title", "summary", "name"],
};
const EVENT: MemoryRecord = MemoryRecord {
    kind: RecordKind::new("event", "events"),
    id_param: "event_id",
    title_fields: &["title", "summary"],
};
const TASK: MemoryRecord = MemoryRecord {
    kind: RecordKind::new("task", "tasks"),
    id_param: "task_id",
    title_fields: &["title"],
};
const TODO: MemoryRecord = MemoryRecord {
    kind: RecordKind::new("todo", "todos"),
    id_param: "todo_id",
    title_fields: &["title"],
};
const DIAGRAM: MemoryRecord = MemoryRecord {
    kind: RecordKind::new("diagram", "diagrams"),
    id_param: "diagram_id",
    title_fields: &["title"],
};
const DOC: MemoryRecord = MemoryRecord {
    kind: RecordKind::new("doc", "docs"),
    id_param: "doc_id",
    title_fields: &["title"],
};

const DECISIONS: RecordKind<'static> = RecordKind::new("decision", "decisions");
const DECISION_TITLE_FIELDS: &[&str] = &["title", "summary", "name"];

/// Statuses that leave a task or a todo open. An update that sets any other
/// status retires the record.
const OPEN_TASK_STATUSES: &[&str] = &["pending", "in_progress", "blocked"];
const OPEN_TODO_STATUSES: &[&str] = &["pending"];

/// Said next to the candidates of a refused `delete_node` or `delete_event`.
const DELETE_ALL_HINT: &str =
    "delete_all=true deletes every record whose title is exactly the one you pass.";

/// Most docs considered when a doc is looked up by title for a write.
const DOC_LOOKUP_LIMIT: i64 = 100;

fn listed_items(collection: &Value) -> &[Value] {
    extract_collection_array(collection)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// Exact (id or exact-title) matches for a `delete_all` bulk delete. Restricting
/// to exact matches keeps bulk delete safe: it removes duplicate rows sharing the
/// looked-up id/title, never loosely-related items.
fn collect_bulk_delete_matches(
    collection: &Value,
    lookup: &str,
    fields: &[&str],
) -> Vec<LookupCandidate> {
    lookup::exact_matches(
        lookup,
        &lookup::candidates_from_items(listed_items(collection), fields),
    )
}

/// Resolve a memory record reference (an id or a title) against a listing from
/// the API, for `memory(action=action_name)`.
fn resolve_from_collection_lookup(
    record: &MemoryRecord,
    action: LookupAction,
    action_name: &str,
    hint: Option<&str>,
    lookup: &str,
    collection: &Value,
) -> Result<Lookup> {
    resolve_memory_reference(
        record,
        action,
        action_name,
        hint,
        lookup,
        &lookup::candidates_from_items(listed_items(collection), record.title_fields),
    )
}

/// The listing the API filtered by the start of an id: it holds a record, and
/// every record in it starts with `prefix`. `None` when the API did not
/// filter (it answered with its newest records, so an id does not start with
/// the prefix), when nothing starts with it, and when the request failed: the
/// caller then matches against its usual listing, as before.
fn filtered_by_id_prefix(prefix: &str, listing: Result<Value>) -> Option<Value> {
    let listing = listing.ok()?;
    let items = listed_items(&listing);
    let filtered = !items.is_empty()
        && items.iter().all(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| lookup::id_starts_with(id, prefix))
        });
    filtered.then_some(listing)
}

/// `listing`, the records a reference is matched against, unless `lookup` is a
/// whole id: that names its record by itself, so nothing is listed for it, and
/// a caller without a workspace can use it too.
async fn unless_whole_id(
    lookup: &str,
    listing: impl std::future::Future<Output = Result<Value>>,
) -> Result<Value> {
    if Uuid::parse_str(lookup.trim()).is_ok() {
        return Ok(Value::Null);
    }
    listing.await
}

/// The events an `event_id` is matched against. The start of an id
/// (`ed61c27e`) is asked of the API, which returns the workspace's events
/// whose id starts with it wherever they sit in the listing and whichever
/// project they are in; anything else, and an API that does not filter, gets
/// the newest hundred of the caller's scope.
async fn events_for_reference(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    event_type: Option<String>,
    lookup: &str,
) -> Result<Value> {
    if let Some(prefix) = lookup::id_prefix(lookup) {
        let asked = client
            .list_memory_events_by_id_prefix(workspace_id, &lookup::canonical_id_prefix(&prefix))
            .await;
        if let Some(listing) = filtered_by_id_prefix(&prefix, asked) {
            return Ok(listing);
        }
    }
    client
        .list_memory_events(workspace_id, project_id, event_type, Some(100))
        .await
}

/// The nodes a `node_id` is matched against. As [`events_for_reference`].
async fn nodes_for_reference(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    node_type: Option<String>,
    lookup: &str,
) -> Result<Value> {
    if let Some(prefix) = lookup::id_prefix(lookup) {
        let asked = client
            .list_memory_nodes_by_id_prefix(workspace_id, &lookup::canonical_id_prefix(&prefix))
            .await;
        if let Some(listing) = filtered_by_id_prefix(&prefix, asked) {
            return Ok(listing);
        }
    }
    client
        .list_memory_nodes(workspace_id, project_id, node_type, Some(100))
        .await
}

fn resolve_memory_reference(
    record: &MemoryRecord,
    action: LookupAction,
    action_name: &str,
    hint: Option<&str>,
    lookup: &str,
    candidates: &[LookupCandidate],
) -> Result<Lookup> {
    let retry = crate::domains::destructive::retry_call(
        "memory",
        action_name,
        &format!("{}=\"<id>\"", record.id_param),
    );
    lookup::resolve_reference(
        &LookupContext {
            kind: record.kind,
            action,
            retry: &retry,
            hint,
            argument: record.id_param,
            listing: &record.listing(),
        },
        lookup,
        candidates,
    )
}

fn is_doc_query_stopword(term: &str) -> bool {
    matches!(
        term,
        "a" | "an"
            | "and"
            | "for"
            | "from"
            | "get"
            | "in"
            | "inside"
            | "look"
            | "lookup"
            | "mcp"
            | "me"
            | "of"
            | "on"
            | "open"
            | "page"
            | "pages"
            | "please"
            | "project"
            | "pull"
            | "read"
            | "repo"
            | "see"
            | "show"
            | "the"
            | "to"
            | "up"
            | "view"
            | "within"
            | "contextstream"
            | "doc"
            | "docs"
            | "document"
            | "documents"
            | "file"
            | "files"
    )
}

fn is_doc_intent_term(term: &str) -> bool {
    matches!(
        term,
        "doc"
            | "docs"
            | "document"
            | "documents"
            | "guide"
            | "manual"
            | "playbook"
            | "readme"
            | "reference"
            | "runbook"
            | "spec"
            | "specs"
    )
}

fn extract_quoted_phrases(query: &str) -> Vec<String> {
    let mut phrases = Vec::new();
    let mut in_quotes = false;
    let mut current = String::new();

    for ch in query.chars() {
        if ch == '"' {
            if in_quotes {
                let normalized = normalize_lookup_text(&current);
                if !normalized.is_empty() {
                    phrases.push(normalized);
                }
                current.clear();
            }
            in_quotes = !in_quotes;
            continue;
        }

        if in_quotes {
            current.push(ch);
        }
    }

    phrases
}

fn query_terms(query: &str) -> Vec<String> {
    normalize_lookup_text(query)
        .split_whitespace()
        .filter(|t| t.len() > 1 && !is_doc_query_stopword(t))
        .map(|t| t.to_string())
        .collect()
}

#[derive(Debug, Clone)]
struct PreparedDocQuery {
    raw: String,
    normalized: String,
    stripped: String,
    quoted_phrases: Vec<String>,
    terms: Vec<String>,
    has_doc_intent: bool,
}

impl PreparedDocQuery {
    fn new(query: &str) -> Self {
        let raw = query.trim().to_string();
        let normalized = normalize_lookup_text(&raw);
        let terms = query_terms(&raw);
        let stripped = terms.join(" ");
        let has_doc_intent = normalized.split_whitespace().any(is_doc_intent_term);
        let quoted_phrases = extract_quoted_phrases(&raw);

        Self {
            raw,
            normalized,
            stripped,
            quoted_phrases,
            terms,
            has_doc_intent,
        }
    }
}

#[derive(Debug, Clone)]
struct DocCandidateScore {
    score: i64,
    match_source: &'static str,
    exact: bool,
}

impl DocCandidateScore {
    fn zero() -> Self {
        Self {
            score: 0,
            match_source: "none",
            exact: false,
        }
    }
}

fn score_doc_candidate(doc: &Value, prepared: &PreparedDocQuery) -> DocCandidateScore {
    let title = doc
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if title.is_empty() {
        return DocCandidateScore::zero();
    }

    let title_norm = normalize_lookup_text(title);
    let id = doc.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();

    let mut best_score = 0i64;
    let mut match_source = "term_overlap";
    let mut exact = false;

    let mut promote = |score: i64, source: &'static str, is_exact: bool| {
        if score > best_score {
            best_score = score;
            match_source = source;
            exact = is_exact;
        }
    };

    if !prepared.raw.is_empty() && !id.is_empty() && id.eq_ignore_ascii_case(&prepared.raw) {
        promote(2_500, "doc_id", true);
    }

    if !prepared.normalized.is_empty() {
        if title_norm == prepared.normalized {
            promote(2_200, "exact_title", true);
        } else if title_norm.contains(&prepared.normalized)
            && prepared.normalized.split_whitespace().count() >= 3
        {
            promote(1_400, "query_substring", false);
        } else if prepared.normalized.contains(&title_norm) && title_norm.len() >= 12 {
            promote(800, "title_in_query", false);
        }
    }

    if !prepared.stripped.is_empty() {
        if title_norm == prepared.stripped {
            promote(2_000, "normalized_title", true);
        } else if title_norm.contains(&prepared.stripped) {
            promote(1_550, "normalized_substring", false);
        } else if prepared.stripped.contains(&title_norm) && title_norm.len() >= 12 {
            promote(850, "title_in_stripped_query", false);
        }
    }

    for phrase in &prepared.quoted_phrases {
        if title_norm == *phrase {
            promote(2_100, "quoted_exact", true);
        } else if title_norm.contains(phrase) {
            promote(1_700, "quoted_phrase", false);
        }
    }

    let matched_terms = prepared
        .terms
        .iter()
        .filter(|term| title_norm.contains(term.as_str()))
        .count();

    if best_score == 0 && matched_terms == 0 {
        return DocCandidateScore::zero();
    }

    let mut score = best_score + matched_terms as i64 * 120;
    if !prepared.terms.is_empty() && matched_terms == prepared.terms.len() {
        score += 360;
        if best_score == 0 {
            match_source = "all_terms";
        }
    } else if matched_terms >= 3 {
        score += 180;
        if best_score == 0 {
            match_source = "strong_overlap";
        }
    } else if matched_terms >= 2 {
        score += 80;
    }

    if prepared.has_doc_intent {
        score += 120;
        if best_score == 0 {
            match_source = "doc_intent_overlap";
        }
    }

    if best_score == 0 && matched_terms == 1 && prepared.terms.len() > 2 {
        return DocCandidateScore::zero();
    }

    DocCandidateScore {
        score,
        match_source,
        exact,
    }
}

/// Whether a doc that the server did not find for a question answers it by its
/// title alone.
///
/// A message of thirty words shares two or three common ones ("release",
/// "build") with most long titles, and a title match stands before every
/// memory: the first row was then a doc about something else. A title answers
/// when the question names at least half of the words that say what the doc is
/// about, and two of them or all, or when the title holds more than half of
/// the question's.
fn title_answers(doc: &Value, prepared: &PreparedDocQuery) -> bool {
    let score = score_doc_candidate(doc, prepared);
    if !matches!(
        score.match_source,
        "term_overlap" | "strong_overlap" | "doc_intent_overlap"
    ) {
        return score.score > 0;
    }
    let title: HashSet<String> =
        query_terms(doc.get("title").and_then(Value::as_str).unwrap_or(""))
            .into_iter()
            .filter(|word| !is_doc_intent_term(word))
            .collect();
    let question: HashSet<&String> = prepared
        .terms
        .iter()
        .filter(|word| !is_doc_intent_term(word))
        .collect();
    let named = title
        .iter()
        .filter(|word| question.iter().any(|asked| is_same_word(word, asked)))
        .count();
    let held = question
        .iter()
        .filter(|asked| title.iter().any(|word| is_same_word(word, asked)))
        .count();
    (named > 0 && named == title.len())
        || (named >= 2 && named * 2 >= title.len())
        || held * 2 > question.len()
}

/// Two forms of one word: "deploy" and "deployment".
fn is_same_word(one: &str, other: &str) -> bool {
    let shorter = one.len().min(other.len());
    one == other || (shorter >= 4 && one.as_bytes()[..shorter] == other.as_bytes()[..shorter])
}

fn annotate_doc_match(mut doc: Value, score: &DocCandidateScore) -> Value {
    if let Some(obj) = doc.as_object_mut() {
        obj.insert("match_score".to_string(), serde_json::json!(score.score));
        obj.insert(
            "match_source".to_string(),
            serde_json::json!(score.match_source),
        );
        obj.insert("exact_match".to_string(), serde_json::json!(score.exact));
    }
    doc
}

fn doc_match_score(doc: &Value) -> i64 {
    doc.get("match_score")
        .and_then(|v| v.as_i64())
        .unwrap_or_default()
}

fn doc_match_source(doc: &Value) -> &str {
    doc.get("match_source")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
}

fn rank_docs_for_query(docs: Vec<Value>, query: &str, limit: usize) -> Vec<Value> {
    let prepared = PreparedDocQuery::new(query);
    let mut scored: Vec<(i64, usize, Value)> = docs
        .into_iter()
        .enumerate()
        .map(|doc| {
            let score = score_doc_candidate(&doc.1, &prepared);
            (score.score, doc.0, annotate_doc_match(doc.1, &score))
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    scored
        .into_iter()
        .filter_map(|(score, _, doc)| if score > 0 { Some(doc) } else { None })
        .take(limit)
        .collect()
}

fn dedupe_docs(docs: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();

    for doc in docs {
        let key = doc
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                doc.get("title")
                    .and_then(|v| v.as_str())
                    .map(|value| value.to_string())
            });

        if let Some(key) = key {
            if seen.insert(key) {
                deduped.push(doc);
            }
        } else {
            deduped.push(doc);
        }
    }

    deduped
}

async fn search_docs_by_title(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    doc_type: Option<&str>,
    is_personal: Option<bool>,
    query: &str,
    limit: Option<i64>,
) -> Result<Vec<Value>> {
    // Boxed: several arms of the memory tool wait for this, and each would hold
    // the state of its requests once more.
    let docs = Box::pin(search_docs_by_title_reporting(
        client,
        workspace_id,
        project_id,
        doc_type,
        is_personal,
        query,
        limit,
        DocBodies::LeftOut,
    ));
    docs.await.map(|found| found.docs)
}

/// The docs a search found.
struct FoundDocs {
    docs: Vec<Value>,
    /// The `linked_workspaces` its query read reported.
    linked_reports: Vec<Value>,
    /// How many docs were looked through, when that was not all of them.
    looked_through: Option<u64>,
}

/// What a doc search says when it was cut short.
fn docs_read_in_part(read: u64) -> String {
    format!(
        "Only the first {} docs were looked through for these, so there may be more.",
        group_digits(read as usize)
    )
}

/// Whether the docs a title search returns carry their bodies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DocBodies {
    /// Of the docs the server matched, for a caller that shows a passage.
    OfMatches,
    /// None: the caller needs ids and titles. Fifty docs with their bodies
    /// came to megabytes for one title.
    LeftOut,
}

/// [`search_docs_by_title`], with what it says of its reading.
#[allow(clippy::too_many_arguments)]
async fn search_docs_by_title_reporting(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    doc_type: Option<&str>,
    is_personal: Option<bool>,
    query: &str,
    limit: Option<i64>,
    bodies: DocBodies,
) -> Result<FoundDocs> {
    let fetch_limit = limit.unwrap_or(50).clamp(5, 100);
    let return_limit = usize::try_from(limit.unwrap_or(10))
        .unwrap_or(1)
        .clamp(1, MEMORY_SEARCH_MOST);
    let query = query.trim();
    let doc_type = doc_type.map(str::to_string);
    let asked = Some(query.to_string());
    // Only the titles of the newest docs are compared with the query.
    let newest_docs = || {
        client.list_doc_summaries(
            workspace_id,
            project_id,
            doc_type.clone(),
            is_personal,
            None,
            Some(fetch_limit),
        )
    };
    // No doc holds every word of most questions, so memory search nearly
    // always needs both lists: it asks for them side by side. For a title the
    // first is mostly enough.
    let (server_docs, listed_beside) = match bodies {
        DocBodies::OfMatches => {
            let (matches, newest) = tokio::join!(
                client.list_docs(
                    workspace_id,
                    project_id,
                    doc_type.clone(),
                    is_personal,
                    asked,
                    Some(fetch_limit),
                ),
                newest_docs(),
            );
            (matches?, Some(newest))
        }
        DocBodies::LeftOut => {
            let matches = client.list_doc_summaries(
                workspace_id,
                project_id,
                doc_type.clone(),
                is_personal,
                asked,
                Some(fetch_limit),
            );
            (matches.await?, None)
        }
    };
    let linked_reports = super::linked_workspaces::linked_workspaces(&server_docs);
    let read_in_part = |answer: &Value| answer.get("looked_through").and_then(Value::as_u64);
    let mut looked_through = read_in_part(&server_docs);
    let mut docs = extract_collection_array(&server_docs)
        .cloned()
        .unwrap_or_default();
    let server_matches = docs.clone();
    let mut near_titles = Vec::new();

    let ranked_server_docs = rank_docs_for_query(docs.clone(), query, return_limit);
    let best_server_score = ranked_server_docs
        .first()
        .map(doc_match_score)
        .unwrap_or_default();

    if ranked_server_docs.is_empty() || best_server_score < DOC_LOCAL_SWEEP_SCORE {
        let newest = match listed_beside {
            Some(newest) => newest?,
            None => newest_docs().await?,
        };
        looked_through = looked_through.or(read_in_part(&newest));
        let listed = extract_collection_array(&newest)
            .cloned()
            .unwrap_or_default();
        if bodies == DocBodies::OfMatches {
            let prepared = PreparedDocQuery::new(query);
            // Where these are all the docs there are, one that shares two
            // words may be the one that is meant. The newest ten of hundreds
            // share them by chance.
            let listed_count = i64::try_from(listed.len()).unwrap_or(i64::MAX);
            let total = newest
                .get("total")
                .or_else(|| newest.pointer("/data/total"))
                .and_then(Value::as_i64);
            let all_docs = super::linked_workspaces::linked_workspaces(&newest).is_empty()
                && total.map_or(listed_count < fetch_limit, |total| total <= listed_count);
            let (answers, others): (Vec<Value>, Vec<Value>) = listed
                .into_iter()
                .partition(|doc| title_answers(doc, &prepared));
            docs.extend(answers);
            if all_docs {
                near_titles = rank_docs_for_query(others, query, return_limit);
            }
        } else {
            docs.extend(listed);
        }
    }

    let mut ranked = rank_docs_for_query(dedupe_docs(docs), query, return_limit);
    keep_unscored_docs(&mut ranked, server_matches, DOC_SERVER_BODY, return_limit);
    keep_unscored_docs(&mut ranked, near_titles, DOC_NEAR_TITLE, return_limit);
    Ok(FoundDocs {
        docs: ranked,
        linked_reports,
        looked_through,
    })
}

/// How a doc the server matched by its body is marked (`match_source`).
const DOC_SERVER_BODY: &str = "server_body";

/// How a doc is marked whose title shares a few words with the question, but
/// does not answer it ([`title_answers`]).
const DOC_NEAR_TITLE: &str = "near_title";

/// In memory search a doc without a score, matched by its body or by a few
/// words of its title, stands after every so many memories
/// ([`build_hybrid_search_results`]).
const MEMORIES_BEFORE_A_BODY_MATCH: usize = 2;

/// The server's doc search reads bodies too; a doc it returned for the query
/// with no title word in common scored 0 here and was dropped, so a runbook
/// was found only by its title words (#416). Such docs follow the title
/// matches, in the server's order. They get no score: that a body holds the
/// words says nothing about how close the doc is. Nor do a few common words
/// in a title.
fn keep_unscored_docs(
    ranked: &mut Vec<Value>,
    docs: Vec<Value>,
    match_source: &'static str,
    limit: usize,
) {
    for doc in docs {
        if ranked.len() >= limit {
            break;
        }
        let Some(id) = doc.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !ranked
            .iter()
            .any(|kept| kept.get("id").and_then(Value::as_str) == Some(id))
        {
            let mut doc = doc;
            if let Some(fields) = doc.as_object_mut() {
                fields.insert("match_score".into(), 0.into());
                fields.insert("match_source".into(), match_source.into());
            }
            ranked.push(doc);
        }
    }
}

fn format_doc_matches(query: &str, docs: &[Value]) -> String {
    let mut text = format!(
        "Found {} docs matching \"{}\":\n\n",
        docs.len(),
        query.trim()
    );

    for (i, doc) in docs.iter().enumerate() {
        let id = doc.get("id").and_then(|v| v.as_str()).unwrap_or("—");
        let title = doc
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Untitled");
        let doc_type = doc
            .get("doc_type")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        text.push_str(&format!(
            "{}. **{}** (id: {}) [{}]",
            i + 1,
            one_line(title),
            id,
            one_line(&super::linked_workspaces::label_with_workspace(
                doc_type, doc
            ))
        ));
        let facts: Vec<String> = [
            day_of(doc),
            doc_length(doc),
            (doc_match_source(doc) == DOC_SERVER_BODY).then(|| "found by its text".to_string()),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !facts.is_empty() {
            text.push_str(&format!(" — {}", facts.join(", ")));
        }
        text.push('\n');
    }

    text.push_str(
        "\nUse memory(action=\"get_doc\", doc_id=\"...\") with one of the IDs, or pass the exact title as doc_id.",
    );
    text
}

/// Resolve a doc reference (an id or a title) for a write, for
/// `memory(action=action_name)`.
async fn resolve_doc_uuid_for_action(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    lookup: &str,
    doc_type: Option<&str>,
    is_personal: Option<bool>,
    action: LookupAction,
    action_name: &str,
) -> Result<Lookup> {
    if let Ok(id) = Uuid::parse_str(lookup.trim()) {
        return Ok(Lookup::Found(lookup::Found::by_id(id)));
    }

    // Search as widely as the API allows, whatever `limit` the caller passed:
    // a second doc with the same title must not fall off the page. No title
    // holds the start of an id: that is matched among the docs listed.
    let matches = if lookup::id_prefix(lookup).is_some() {
        listed_docs(client, workspace_id, project_id, doc_type, is_personal).await?
    } else {
        search_docs_by_title(
            client,
            workspace_id,
            project_id,
            doc_type,
            is_personal,
            lookup,
            Some(DOC_LOOKUP_LIMIT),
        )
        .await?
    };
    // A doc read from a linked workspace is read only here: a title never picks one to change
    // or delete (shared knowledge never writes through a link).
    let (linked, matches): (Vec<Value>, Vec<Value>) = matches
        .into_iter()
        .partition(super::linked_workspaces::is_linked);
    if matches.is_empty() && !linked.is_empty() {
        let mut names: Vec<String> = Vec::new();
        for doc in &linked {
            if let Some(name) = super::linked_workspaces::linked_workspace_name(doc) {
                let name = one_line(name);
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        return Err(Error::Validation(format!(
            "No doc in this workspace matches \"{}\"; nothing was {}. The docs that do are in linked workspaces ({}), which are read only here. To change one, work in its own workspace.",
            lookup.trim(),
            action.done,
            names.join(", ")
        )));
    }
    resolve_memory_reference(
        &DOC,
        action,
        action_name,
        None,
        lookup,
        &lookup::candidates_from_items(&matches, DOC.title_fields),
    )
}

/// One unfiltered page of the caller's docs, for the start of an id.
async fn listed_docs(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    doc_type: Option<&str>,
    is_personal: Option<bool>,
) -> Result<Vec<Value>> {
    let listed = client
        .list_doc_summaries(
            workspace_id,
            project_id,
            doc_type.map(str::to_string),
            is_personal,
            None,
            Some(DOC_LOOKUP_LIMIT),
        )
        .await?;
    Ok(listed_items(&listed).to_vec())
}

fn extract_memory_search_results(value: &Value) -> Vec<Value> {
    extract_primary_object(value, &["results"])
        .get("results")
        .and_then(|v| v.as_array())
        .cloned()
        .or_else(|| extract_collection_array(value).cloned())
        .unwrap_or_default()
}

fn memory_search_degraded_reason(value: &Value) -> Option<&'static str> {
    let payload = extract_primary_object(value, &["results", "degraded", "degraded_reason"]);
    if !payload
        .get("degraded")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }

    Some(
        match payload.get("degraded_reason").and_then(Value::as_str) {
            Some("vector_timeout") => "vector_timeout",
            Some("vector_unavailable") => "vector_unavailable",
            Some("memory_search_unavailable") => "memory_search_unavailable",
            // Do not promote arbitrary backend text into the MCP envelope.
            _ => "memory_search_degraded",
        },
    )
}

fn memory_search_error_allows_docs_fallback(error: &Error) -> bool {
    match error {
        Error::Network(_) | Error::Timeout(_) => true,
        Error::Http { status, .. } => matches!(status, 408 | 500 | 502 | 503 | 504),
        // Authentication, authorization, validation, billing, and rate-limit
        // errors remain actionable and must not be disguised as an empty hit.
        _ => false,
    }
}

/// How many characters a doc's body has: counted, or as the API states it for
/// a doc listed without its body.
fn doc_content_chars(doc: &Value) -> Option<usize> {
    doc.get("content_chars")
        .and_then(Value::as_u64)
        .and_then(|chars| usize::try_from(chars).ok())
        .or_else(|| Some(doc.get("content")?.as_str()?.chars().count()))
}

fn normalize_doc_search_result(doc: &Value) -> Value {
    // A doc listed without its body brings a preview of its own.
    let preview = ["content", "preview"]
        .into_iter()
        .filter_map(|field| doc.get(field)?.as_str())
        .find(|text| !text.trim().is_empty())
        .map(|text| truncate_preview(text, 150));
    let mut normalized = serde_json::json!({
        "entity_type": "doc",
        "id": doc.get("id").and_then(|v| v.as_str()).unwrap_or("unknown"),
        "title": doc.get("title").and_then(|v| v.as_str()).unwrap_or("Untitled"),
        "preview": preview,
        "score": doc_match_score(doc),
        "match_source": doc_match_source(doc),
        "doc_type": doc.get("doc_type").and_then(|v| v.as_str()).unwrap_or("unknown"),
    });
    if let Some(chars) = doc_content_chars(doc) {
        normalized["content_chars"] = chars.into();
    }
    if let Some(updated) = doc.get("updated_at").filter(|at| at.is_string()) {
        normalized["updated_at"] = updated.clone();
    }
    // Shared knowledge: a doc from a linked workspace keeps its workspace (#486).
    if let Some(name) = super::linked_workspaces::linked_workspace_name(doc) {
        normalized["linked"] = Value::Bool(true);
        normalized["workspace_name"] = Value::String(name.to_string());
        if let Some(id) = super::linked_workspaces::linked_workspace_id(doc) {
            normalized["workspace_id"] = Value::String(id.to_string());
        }
    }
    normalized
}

fn normalize_memory_search_result(item: &Value) -> Value {
    let mut normalized = serde_json::json!({
        "entity_type": "memory",
        "id": extract_memory_result_id(item),
        "title": extract_display_title(item),
        "preview": extract_content_preview(item),
        "score": extract_memory_result_score(item),
        "match_source": "memory_search",
        "node_type": extract_memory_result_type(item),
    });
    for field in ["result_type", "occurred_at", "valid_from", "updated_at"] {
        if let Some(value) = item
            .get(field)
            .or_else(|| item.get("metadata")?.get(field))
            .filter(|value| value.is_string())
        {
            normalized[field] = value.clone();
        }
    }
    // Shared knowledge: a hit from a linked workspace keeps its workspace.
    if let Some(name) = super::linked_workspaces::linked_workspace_name(item) {
        normalized["linked"] = Value::Bool(true);
        normalized["workspace_name"] = Value::String(name.to_string());
        if let Some(id) = super::linked_workspaces::linked_workspace_id(item) {
            normalized["workspace_id"] = Value::String(id.to_string());
        }
    }
    normalized
}

fn result_score(item: &Value) -> i64 {
    item.get("score")
        .and_then(|v| v.as_i64())
        .unwrap_or_default()
}

fn is_doc_row(item: &Value) -> bool {
    item.get("entity_type").and_then(Value::as_str) == Some("doc")
}

/// The rows of a memory search: docs whose title matches and memories by
/// score, a doc first among equals.
///
/// A doc the server matched only by its body has no score to compare. It once
/// got the most a memory can have, so that memories would not push it out
/// (#416); then such docs stood before every memory, and a common word in ten
/// docs left no room for the closest memory. So each takes the place after
/// two more memories, in the server's order, and those left over follow the
/// last memory. Its `score` is that of the row it follows, so that a program
/// that sorts by score keeps the order.
fn build_hybrid_search_results(
    memory_results: &[Value],
    docs: &[Value],
    limit: usize,
) -> Vec<Value> {
    let (unscored, mut ranked): (Vec<Value>, Vec<Value>) = docs
        .iter()
        .map(normalize_doc_search_result)
        .partition(|doc| {
            let source = doc.get("match_source").and_then(Value::as_str);
            matches!(source, Some(DOC_SERVER_BODY | DOC_NEAR_TITLE))
        });
    ranked.extend(memory_results.iter().map(normalize_memory_search_result));
    ranked.sort_by(|a, b| {
        result_score(b)
            .cmp(&result_score(a))
            .then_with(|| is_doc_row(b).cmp(&is_doc_row(a)))
    });

    let mut unscored = unscored.into_iter();
    let mut results: Vec<Value> = Vec::with_capacity(limit);
    let mut memories = 0;
    for row in ranked {
        let is_memory = !is_doc_row(&row);
        results.push(row);
        if is_memory {
            memories += 1;
            if memories % MEMORIES_BEFORE_A_BODY_MATCH == 0 {
                push_unscored(&mut results, unscored.next());
            }
        }
    }
    for doc in unscored {
        push_unscored(&mut results, Some(doc));
    }
    results.truncate(limit);
    results
}

/// Puts `doc` last, with the score of the row before it.
fn push_unscored(results: &mut Vec<Value>, doc: Option<Value>) {
    let Some(mut doc) = doc else {
        return;
    };
    doc["score"] = results.last().map_or(0, result_score).into();
    results.push(doc);
}

#[cfg(test)]
fn format_hybrid_search_results(query: &str, results: &[Value]) -> String {
    format_hybrid_search_results_with(query, results, &HashMap::new(), results.len())
}

/// Which record a row is, as its label and the call that reads it name it;
/// `None` when the row does not say.
fn record_kind(row: &Value) -> Option<&'static str> {
    if is_doc_row(row) {
        return Some("doc");
    }
    match row.get("result_type").and_then(Value::as_str) {
        Some("Event") => Some("event"),
        Some("KnowledgeNode") => Some("node"),
        _ => None,
    }
}

/// The calls that return a listed record whole, for the kinds listed.
fn whole_record_calls(rows: &[Value]) -> Option<String> {
    let calls: Vec<String> = [
        ("doc", "get_doc", "doc_id"),
        ("node", "get_node", "node_id"),
        ("event", "get_event", "event_id"),
    ]
    .into_iter()
    .filter(|(kind, ..)| rows.iter().any(|row| record_kind(row) == Some(*kind)))
    .map(|(kind, action, argument)| {
        format!("memory(action=\"{action}\", {argument}=\"<id>\") for {kind}/…")
    })
    .collect();
    (!calls.is_empty()).then(|| format!("Whole records: {}.", calls.join(", ")))
}

/// The answer's text: each row with what it is, its title and id, the day it
/// is from, and the excerpt that answers the query, or its preview (the
/// structured half keeps the preview). `found` rows were found in all.
fn format_hybrid_search_results_with(
    query: &str,
    results: &[Value],
    excerpts: &HashMap<String, String>,
    found: usize,
) -> String {
    if results.is_empty() {
        return format!("No memory or doc matches found for \"{}\".", query.trim());
    }

    let mut text = format!(
        "Found {} memory/doc matches for \"{}\":\n\n",
        results.len(),
        query.trim()
    );

    for (i, item) in results.iter().enumerate() {
        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("unknown");
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Untitled");
        let record_type = item
            .get(if is_doc_row(item) {
                "doc_type"
            } else {
                "node_type"
            })
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let label = match record_kind(item) {
            Some(kind) => format!("{kind}/{record_type}"),
            None => record_type.to_string(),
        };

        let label = super::linked_workspaces::label_with_workspace(&label, item);
        text.push_str(&format!(
            "{}. [{}] **{}** (id: {})",
            i + 1,
            one_line(&label),
            one_line(title),
            one_line(id)
        ));
        let facts: Vec<String> = [
            day_of(item),
            doc_content_chars(item).map(|chars| format!("{} characters", group_digits(chars))),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !facts.is_empty() {
            text.push_str(&format!(" — {}", facts.join(", ")));
        }
        text.push('\n');

        if let Some(preview) = excerpts
            .get(id)
            .map(String::as_str)
            .or_else(|| item.get("preview").and_then(|v| v.as_str()))
            .filter(|preview| bare_heading(preview) != bare_heading(title))
        {
            if !preview.trim().is_empty() {
                text.push_str(&format!("   {}\n", one_line(preview)));
            }
        }

        text.push('\n');
    }

    if found > results.len() {
        let way = if results.len() < MEMORY_SEARCH_MOST {
            format!("a higher limit (at most {MEMORY_SEARCH_MOST}) lists them")
        } else {
            "more of the words you look for, or a narrower filter, brings them up".to_string()
        };
        text.push_str(&format!(
            "{} more were found; {way}.\n",
            group_digits(found - results.len())
        ));
    }
    if let Some(calls) = whole_record_calls(results) {
        text.push_str(&calls);
        text.push('\n');
    }
    text
}

fn scope_uuid_to_string(scope: Option<Uuid>) -> Option<String> {
    scope.map(|value| value.to_string())
}

async fn execute_write_with_scope_recovery<P, R, F, Fut, S>(
    client: &ContextStreamClient,
    session: &Arc<mcp_session::SessionManager>,
    raw_workspace_id: Option<&str>,
    raw_project_id: Option<&str>,
    mut params: P,
    set_scope: S,
    operation: F,
) -> Result<(R, ResolvedWriteScope)>
where
    P: Clone,
    F: Fn(ContextStreamClient, P) -> Fut,
    Fut: std::future::Future<Output = Result<R>>,
    S: Fn(&mut P, Option<Uuid>, Option<Uuid>) + Copy,
{
    let mut scope =
        resolve_write_scope(client, session.as_ref(), raw_workspace_id, raw_project_id).await?;
    set_scope(&mut params, scope.workspace_id, scope.project_id);

    match operation(client.clone(), params.clone()).await {
        Ok(result) => Ok((result, scope)),
        Err(err) => {
            scope = recover_write_scope_after_project_error(
                client,
                session.as_ref(),
                raw_workspace_id,
                raw_project_id,
                err,
            )
            .await?;
            set_scope(&mut params, scope.workspace_id, scope.project_id);
            let result = operation(client.clone(), params).await?;
            Ok((result, scope))
        }
    }
}

// ============================================================================
// Memory Search Tool
// ============================================================================

/// Input for memory search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySearchInput {
    pub query: String,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub node_type: Option<String>,
    pub limit: Option<i64>,
    /// Only the caller's private matches, or only the team's.
    #[serde(default)]
    pub is_personal: Option<bool>,
}

fn build_memory_search_input(
    query: String,
    workspace_id: Option<String>,
    project_id: Option<String>,
    resolved_workspace_id: Option<Uuid>,
    resolved_project_id: Option<Uuid>,
    node_type: Option<String>,
    limit: Option<i64>,
) -> MemorySearchInput {
    MemorySearchInput {
        query,
        workspace_id: workspace_id.or_else(|| scope_uuid_to_string(resolved_workspace_id)),
        project_id: project_id.or_else(|| scope_uuid_to_string(resolved_project_id)),
        node_type,
        limit,
        is_personal: None,
    }
}

/// Memory search tool handler.
pub struct MemorySearchTool {
    client: ContextStreamClient,
}

impl MemorySearchTool {
    pub fn new(client: ContextStreamClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl ToolHandler for MemorySearchTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let input: MemorySearchInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;

        if input.query.trim().is_empty() {
            return Err(Error::Validation("query is required".to_string()));
        }

        let explicit_workspace_id = input
            .workspace_id
            .as_ref()
            .and_then(|s| Uuid::parse_str(s).ok());
        let explicit_project_id = input
            .project_id
            .as_ref()
            .and_then(|s| Uuid::parse_str(s).ok());
        let task_auth = mcp_client::get_task_auth_override();
        let task_workspace_id = task_auth.as_ref().and_then(|auth| auth.workspace_id);
        let workspace_id = explicit_workspace_id.or(task_workspace_id);
        let project_id = explicit_project_id.or_else(|| {
            if explicit_workspace_id.is_some() && explicit_workspace_id != task_workspace_id {
                None
            } else {
                task_auth.as_ref().and_then(|auth| auth.project_id)
            }
        });

        let query = input.query.clone();
        let limit = input.limit;
        // Only a type the caller names filters. One guessed from the query's
        // words ("what does", "risk", "goal", "prefer") hid every other
        // type that matched, with nothing saying so (#408); the API ranks
        // the closest rows first without it.
        let effective_node_type = input.node_type.clone();
        let caller_cache_identity = current_memory_cache_identity();

        // Cache check: identical scope + query + node_type + limit in the
        // warm window → return prior rendered result with [MEMORY_CACHED]
        // marker. Skips the parallel memory-search + docs-search round-trips.
        let cache_key = memory_search_cache_key_for_caller(
            caller_cache_identity.as_deref(),
            workspace_id,
            project_id,
            &query,
            effective_node_type.as_deref(),
            limit,
        )
        // Three questions with three answers.
        .map(|key| match input.is_personal {
            Some(personal) => format!("{key}:is_personal={personal}"),
            None => key,
        });
        if let Some(cache_key) = cache_key.as_deref() {
            if let Some((cached_text, cached_structured)) = memory_search_cache().get(cache_key) {
                tracing::debug!("memory search cache hit");
                let marked = format!(
                    "[MEMORY_CACHED] Same memory search as the previous identical call (<{}s ago); \
                     returning cached result. Change query/node_type/limit to refresh.\n\n{}",
                    MEMORY_SEARCH_CACHE_TTL.as_secs(),
                    cached_text
                );
                return Ok(ToolResult::with_structured(marked, cached_structured));
            }
        }
        let params = MemorySearchParams {
            query: query.clone(),
            workspace_id,
            project_id,
            node_type: effective_node_type,
            limit,
            is_personal: input.is_personal,
            ..Default::default()
        };
        // The docs' API gives the private ones with the team's, so it takes
        // more than one page to find the team's.
        let docs_timeout = match input.is_personal {
            Some(false) => MEMORY_SEARCH_TEAM_DOCS_TIMEOUT,
            _ => MEMORY_SEARCH_DOCS_TIMEOUT,
        };

        let tool_deadline = tokio::time::Instant::now() + MEMORY_SEARCH_TOOL_TIMEOUT;
        let memory_client = self.client.clone();
        let docs_client = self.client.clone();
        let (response, docs) = tokio::join!(
            async {
                tokio::time::timeout_at(tool_deadline, memory_client.search_memory(params))
                    .await
                    .map_err(|_| Error::Timeout(MEMORY_SEARCH_TOOL_TIMEOUT.as_secs()))?
            },
            async {
                tokio::time::timeout(
                    docs_timeout,
                    mcp_client::with_list_time(
                        MEMORY_SEARCH_DOCS_PAGES_TIME,
                        search_docs_by_title_reporting(
                            &docs_client,
                            workspace_id,
                            project_id,
                            None,
                            input.is_personal,
                            &query,
                            limit,
                            DocBodies::OfMatches,
                        ),
                    ),
                )
                .await
                .map_err(|_| Error::Timeout(docs_timeout.as_secs()))?
            }
        );
        let (docs, doc_reports, docs_looked_through) = match docs {
            Ok(found) => (Ok(found.docs), found.linked_reports, found.looked_through),
            Err(error) => (Err(error), Vec::new(), None),
        };
        let (response, docs, memory_transport_degraded, docs_degraded) = match (response, docs) {
            (Ok(response), Ok(docs)) => (response, docs, false, false),
            (Err(memory_error), Ok(docs))
                if memory_search_error_allows_docs_fallback(&memory_error) =>
            {
                // The docs branch is independently scope-bound. Preserve its
                // useful evidence when the memory API is unavailable instead
                // of discarding the whole tool response (and tempting callers
                // into another identical request). Keep the marker generic so
                // backend topology and failure details never cross the wire.
                tracing::warn!(error = %memory_error, "memory search API unavailable; returning scoped document fallback");
                (
                    serde_json::json!({
                        "results": [],
                        "total": 0,
                        "degraded": true,
                        "degraded_reason": "memory_search_unavailable",
                    }),
                    docs,
                    true,
                    false,
                )
            }
            (Err(memory_error), Ok(_docs)) => return Err(memory_error),
            (Ok(response), Err(docs_error)) => {
                tracing::warn!(error = %docs_error, "document lookup unavailable; preserving memory search results");
                (response, Vec::new(), false, true)
            }
            (Err(memory_error), Err(_docs_error)) => return Err(memory_error),
        };

        let api_memory_degraded_reason = memory_search_degraded_reason(&response);
        let memory_degraded = memory_transport_degraded || api_memory_degraded_reason.is_some();

        let memory_results = extract_memory_search_results(&response);
        let hybrid_results = build_hybrid_search_results(
            &memory_results,
            &docs,
            usize::try_from(limit.unwrap_or(10))
                .unwrap_or(1)
                .clamp(1, MEMORY_SEARCH_MOST),
        );
        let found = memory_results.len() + docs.len();

        let mut doc_detail_degraded = false;
        // A search whose query names one doc (the rule in `lookup`) also
        // shows that doc.
        let named_doc = lookup::resolve(
            &query,
            &lookup::candidates_from_items(&docs, DOC.title_fields),
            DOC.kind,
            false,
        );
        let mut resolved_doc = match named_doc {
            lookup::Outcome::Found { id: doc_uuid, .. } => {
                let now = tokio::time::Instant::now();
                let detail_deadline =
                    std::cmp::min(tool_deadline, now + MEMORY_SEARCH_DOC_DETAIL_TIMEOUT);
                let detail = if detail_deadline <= now {
                    Err(Error::Timeout(1))
                } else {
                    match tokio::time::timeout_at(detail_deadline, self.client.get_doc(doc_uuid))
                        .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(Error::Timeout(
                            MEMORY_SEARCH_DOC_DETAIL_TIMEOUT.as_secs().max(1),
                        )),
                    }
                };
                match detail {
                    Ok(mut doc) => {
                        carry_linked_label(&mut doc, &docs, doc_uuid);
                        Some(doc)
                    }
                    Err(error) => {
                        doc_detail_degraded = true;
                        tracing::warn!(error = %error, "document detail lookup unavailable; preserving ranked matches");
                        None
                    }
                }
            }
            _ => None,
        };

        let excerpts = memory_hit_excerpts(&query, &memory_results, &docs, &hybrid_results);
        let rows = format_hybrid_search_results_with(&query, &hybrid_results, &excerpts, found);
        let text = match resolved_doc.as_mut() {
            Some(doc) => format!(
                "Resolved doc query \"{}\".\n\n{}\n\nRelated matches:\n\n{rows}",
                query,
                show_doc_part(doc, None, Some(NAMED_DOC_CHARS), true),
            ),
            None => rows,
        };
        // The rows show what answers the query in each doc; `get_doc` reads
        // one whole.
        let mut docs = docs;
        docs.iter_mut().for_each(slim_listed_doc);
        let mut notices = Vec::new();
        let mut degraded_sources = Vec::new();
        if memory_degraded {
            degraded_sources.push("memory");
            notices.push("[MEMORY_DEGRADED] Some memory retrieval stages were unavailable; returning scoped fallback evidence without replaying failed requests.");
        }
        if docs_degraded {
            degraded_sources.push("docs");
        }
        if doc_detail_degraded {
            degraded_sources.push("doc_detail");
        }
        if docs_degraded || doc_detail_degraded {
            notices.push(
                "[DOCS_DEGRADED] Document lookup was unavailable; returning scoped memory matches.",
            );
        }
        let degraded = !degraded_sources.is_empty();
        let text = if notices.is_empty() {
            text
        } else {
            format!("{}\n\n{text}", notices.join("\n"))
        };
        let looked_through = response.get("looked_through").and_then(Value::as_u64);
        let text = match (looked_through, input.is_personal) {
            (Some(read), Some(personal)) => format!(
                "{text}\n\nOnly the best {} matches were looked through for {} ones, so there may be more. More exact words bring others.",
                group_digits(read as usize),
                if personal { "your private" } else { "the team's" }
            ),
            _ => text,
        };
        let unmarked = response.get("unmarked").and_then(Value::as_u64);
        let text = match unmarked {
            Some(left_out) => format!(
                "{text}\n\nLeft out: {} for which the server did not say whether private or the team's. The same search may show more in a moment; without is_personal it shows them all.",
                if left_out == 1 {
                    "1 match".to_string()
                } else {
                    format!("{} matches", group_digits(left_out as usize))
                }
            ),
            None => text,
        };
        let text = match docs_looked_through {
            Some(read) => format!("{text}\n\n{}", docs_read_in_part(read)),
            None => text,
        };
        // What the answer shows from each linked workspace, its docs included.
        let mut shown: Vec<&Value> = hybrid_results.iter().collect();
        if let Some(detail) = resolved_doc
            .as_ref()
            .map(|doc| extract_primary_object(doc, &["id", "title", "content"]))
        {
            if !hybrid_results
                .iter()
                .any(|row| row.get("id").is_some() && row.get("id") == detail.get("id"))
            {
                shown.push(detail);
            }
        }
        let linked_reports = super::linked_workspaces::answer_reports(
            &[
                super::linked_workspaces::linked_workspaces(&response),
                doc_reports,
            ],
            &shown,
        );
        let text = match super::linked_workspaces::linked_footer(
            &serde_json::json!({ "linked_workspaces": linked_reports }),
        ) {
            Some(footer) => format!("{text}\n\n{footer}"),
            None => text,
        };

        let structured = serde_json::json!({
            "query": query,
            "linked_workspaces": linked_reports,
            "results": hybrid_results,
            "doc_matches": docs,
            "resolved_doc": resolved_doc,
            "memory_results": memory_results,
            "looked_through": looked_through,
            "unmarked": unmarked,
            "docs_looked_through": docs_looked_through,
            "degraded": degraded,
            "degraded_sources": degraded_sources,
            "memory_degraded_reason": api_memory_degraded_reason
                .or(memory_transport_degraded.then_some("memory_search_unavailable")),
        });

        // A part of the matches is not kept: the next search may read them all.
        let whole = looked_through.is_none() && unmarked.is_none();
        if !degraded && whole && docs_looked_through.is_none() {
            if let Some(cache_key) = cache_key {
                put_memory_search_cache(
                    caller_cache_identity.as_deref(),
                    cache_key,
                    (text.clone(), structured.clone()),
                );
            }
        }

        Ok(ToolResult::with_structured(text, structured))
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "memory_search".to_string(),
            title: "Search Memory".to_string(),
            description:
                "Search the project memory for facts, decisions, preferences, and lessons, and return relevant docs alongside memory nodes when they match the query. Reuse the current project_id from init/context for project-scoped lookups."
                    .to_string(),
            category: ToolCategory::Memory,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Search project memory")
            .string("query", "Search query", true)
            .uuid(
                "workspace_id",
                "Workspace ID. Reuse the current workspace_id from init/context when overriding session scope.",
                false,
            )
            .uuid(
                "project_id",
                "Project ID. Reuse the current project_id returned by init/context for project-scoped memory lookups.",
                false,
            )
            .string_enum("node_type", "Filter by node type", VALID_NODE_TYPES, false)
            .integer("limit", "Maximum results", false)
            .build()
    }
}

// ============================================================================
// Memory Create Node Tool
// ============================================================================

/// Input for creating a memory node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMemoryNodeInput {
    pub node_type: String,
    pub title: String,
    pub content: Option<String>,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub metadata: Option<Value>,
    /// Passed to the API only when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_personal: Option<bool>,
}

/// Create memory node tool handler.
pub struct CreateMemoryNodeTool {
    client: ContextStreamClient,
    session: Arc<mcp_session::SessionManager>,
}

impl CreateMemoryNodeTool {
    pub fn new(client: ContextStreamClient, session: Arc<mcp_session::SessionManager>) -> Self {
        Self { client, session }
    }
}

#[async_trait]
impl ToolHandler for CreateMemoryNodeTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let input: CreateMemoryNodeInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;

        let node_type = normalize_node_type(&input.node_type)?;

        if input.title.trim().is_empty() {
            return Err(Error::Validation("title is required".to_string()));
        }

        let params = CreateMemoryNodeParams {
            node_type,
            title: input.title.clone(),
            content: input.content,
            workspace_id: None,
            project_id: None,
            metadata: input.metadata,
            is_personal: input.is_personal,
        };

        let (mut result, scope) = execute_write_with_scope_recovery(
            &self.client,
            &self.session,
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
            params,
            |params, workspace_id, project_id| {
                params.workspace_id = workspace_id;
                params.project_id = project_id;
            },
            |client, params| async move { client.create_memory_node(params).await },
        )
        .await?;
        attach_scope_recovery_metadata(&mut result, &scope);

        let node_type = result
            .get("node_type")
            .or_else(|| result.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let title = result
            .get("title")
            .or_else(|| result.get("summary"))
            .and_then(|v| v.as_str())
            .unwrap_or("Untitled");
        let id = result
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        let text = format!("Created {} node: {}\nID: {}", node_type, title, id);

        let mut output = ToolResult::with_structured(text, result);
        if let Some(note) = scope.note {
            output = output.with_prefix(format!("{}\n", note));
        }
        Ok(output)
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "memory_create_node".to_string(),
            title: "Create Memory Node".to_string(),
            description: "Create a new memory node (fact, decision, preference, constraint, habit, or lesson).".to_string(),
            category: ToolCategory::Memory,
            annotations: ToolAnnotations::write(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("Create a memory node")
            .string_enum(
                "node_type",
                "Type of node to create",
                VALID_NODE_TYPES,
                true,
            )
            .string("title", "Short descriptive title", true)
            .string("content", "Full content/details", false)
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .boolean(
                "is_personal",
                "true keeps the node to you, false shares it with the workspace's team. Omit for the default.",
                false,
            )
            .build()
    }
}

// ============================================================================
// Memory Decisions Tool
// ============================================================================

/// Input for listing decisions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryDecisionsInput {
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub query: Option<String>,
    /// TypeScript uses `category` for filtering decisions; accept both.
    pub category: Option<String>,
    pub limit: Option<i64>,
    /// `recency` | `relevance` (server default: relevance).
    #[serde(default)]
    pub sort: Option<String>,
    /// `active` | `superseded` | `disputed` | `verified` | `all` (server default: active).
    #[serde(default)]
    pub status: Option<String>,
    /// ISO-8601 lower bound on the decision timestamp.
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub offset: Option<i64>,
    #[serde(default)]
    pub source: Option<String>,
}

/// Valid `sort` values for the typed decisions listing.
pub const DECISION_SORTS: &[&str] = &["recency", "relevance"];
/// Valid `status` filters for the typed decisions listing.
pub const DECISION_STATUSES: &[&str] = &["active", "superseded", "disputed", "verified", "all"];

fn normalize_decision_sort(raw: Option<&str>) -> Result<Option<String>> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => {
            let lower = value.to_ascii_lowercase();
            if DECISION_SORTS.contains(&lower.as_str()) {
                Ok(Some(lower))
            } else {
                Err(Error::Validation(format!(
                    "Invalid sort '{value}'. Use one of: {}",
                    DECISION_SORTS.join(", ")
                )))
            }
        }
    }
}

fn normalize_decision_status(raw: Option<&str>) -> Result<Option<String>> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => {
            let lower = value.to_ascii_lowercase();
            if DECISION_STATUSES.contains(&lower.as_str()) {
                Ok(Some(lower))
            } else {
                Err(Error::Validation(format!(
                    "Invalid status '{value}'. Use one of: {}",
                    DECISION_STATUSES.join(", ")
                )))
            }
        }
    }
}

/// The first line of a `decision_action` answer (#404). The API answers
/// `{"id", "action", "status", "audit": {"reason", …}}`: the new state is the
/// top-level `status`, and a status back means the action applied. An older
/// answer may still carry `applied` and a `decision` object.
fn decision_action_line(action: &str, decision_id: Uuid, result: &Value) -> String {
    let decision = result.get("decision").filter(|value| value.is_object());
    let status = decision
        .and_then(|decision| decision_str(decision, &["status"]))
        .or_else(|| decision_str(result, &["status"]));
    let applied = result
        .get("applied")
        .and_then(Value::as_bool)
        .or(status.map(|_| true))
        .map_or_else(|| "unknown".to_string(), |applied| applied.to_string());
    let title = decision
        .map(extract_display_title)
        .filter(|title| !title.trim().is_empty() && title != &decision_id.to_string());
    let mut line = format!("[DECISION_ACTION] {action} applied={applied}");
    if let Some(title) = title {
        line.push_str(&format!(" — {title}"));
    }
    line.push_str(&format!(
        " (id={decision_id}) status={}\n",
        status.unwrap_or("unknown")
    ));
    if let Some(reason) = result
        .get("audit")
        .and_then(|audit| audit.get("reason"))
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
    {
        line.push_str(&format!("   reason: {reason}\n"));
    }
    line
}

fn decision_str<'a>(node: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        node.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                node.get("metadata")
                    .and_then(|meta| meta.get(*key))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
    })
}

/// Render one `[PARTIAL]` line per `degraded` entry of a typed envelope.
pub(crate) fn render_degraded_lines(envelope: &Value) -> String {
    let mut text = String::new();
    if let Some(entries) = envelope.get("degraded").and_then(Value::as_array) {
        for entry in entries {
            let source = entry
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("server");
            let detail = entry
                .get("detail")
                .and_then(Value::as_str)
                .or_else(|| entry.get("reason").and_then(Value::as_str))
                .unwrap_or("degraded");
            text.push_str(&format!("[PARTIAL] {source}: {detail}\n"));
        }
    }
    text
}

/// The most a listed decision says of the options turned down for it.
const TURNED_DOWN_CHARS: usize = 240;

/// The most rows a memory search lists.
const MEMORY_SEARCH_MOST: usize = 25;

/// Which decisions of other sessions this one may contradict, with the ids
/// `decision_action` takes. The API flags them; a reader that is not told
/// follows one of two decisions that exclude each other.
fn possible_conflict_line(decision: &Value) -> Option<String> {
    let note = crate::domains::grounding::decision_conflict_note(decision)?;
    let ids: Vec<String> = decision
        .get("possible_conflicts")
        .or_else(|| decision.pointer("/metadata/possible_conflicts"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|other| other.get("id").and_then(Value::as_str))
        .map(one_line)
        .filter(|id| !id.is_empty())
        .take(2)
        .collect();
    let note = one_line(&note);
    Some(match ids.as_slice() {
        [] => note,
        [id] => format!("{note} (id: {id})"),
        _ => format!("{note} (ids: {})", ids.join(", ")),
    })
}

/// What became of the decision a new one was to replace. The new one is saved
/// in every case; the old one may still stand.
fn replaced_decision_line(answer: &Value, asked: Option<Uuid>) -> Option<String> {
    let new_id = answer
        .get("id")
        .and_then(Value::as_str)
        .map_or_else(|| "<id of this one>".to_string(), one_line);
    let named = answer
        .get("superseded")
        .and_then(Value::as_str)
        .map(one_line)
        .or_else(|| asked.map(|id| id.to_string()))
        .unwrap_or_else(|| "the older decision".to_string());
    match answer.get("supersede_status").and_then(Value::as_str)? {
        "done" => Some(format!("Replaced: {named} is superseded by this decision.")),
        "same_decision" => Some(format!(
            "Nothing was replaced: {named} is this same decision."
        )),
        "not_an_id" => Some(format!(
            "NOT replaced: no decision has the id {named}. memory(action=\"decisions\", query=\"...\") finds the one you mean."
        )),
        _ => Some(format!(
            "NOT replaced: {named} still stands beside this decision. memory(action=\"decision_action\", decision_action=\"supersede\", decision_id=\"{named}\", successor_id=\"{new_id}\") retires it."
        )),
    }
}

/// Render the `decisions.v1` envelope as typed `[DECISION]` lines.
///
/// Missing typed fields render as `unknown` / `none`; nothing is inferred.
pub(crate) fn render_decisions_envelope(
    envelope: &Value,
    requested_sort: Option<&str>,
    requested_status: Option<&str>,
    offset: Option<i64>,
) -> String {
    let items = envelope
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = envelope
        .get("total")
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(items.len());
    let sort = envelope
        .get("sort")
        .and_then(Value::as_str)
        .or(requested_sort)
        .unwrap_or("relevance");
    let status_filter = requested_status.unwrap_or("active");
    // The API read only part of a long list: its total counts what it read
    // (#452), and the "of N" grew with the offset.
    let total_text = if envelope
        .get("total_is_lower_bound")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        format!("at least {total}")
    } else {
        total.to_string()
    };
    let start = offset.unwrap_or(0).max(0);
    let mut text = String::new();

    if items.is_empty() && start > 0 {
        // A page past the end is not an empty decision log (#452).
        text.push_str(&format!(
            "No decisions at offset {start} (status={status_filter}): the list has {total_text}. Pass a smaller offset (offset=0 for the first page).\n"
        ));
    } else if items.is_empty() {
        text.push_str(&format!(
            "No decisions recorded yet (status={status_filter}).\n"
        ));
    } else {
        text.push_str(&format!(
            "[DECISIONS] {} of {total_text} decision(s) (sort={sort}, status={status_filter}):\n\n",
            items.len()
        ));
        // One allowance of row text for the whole answer, spent in the
        // order the decisions are listed.
        let mut answer = AnswerText::new();
        // The workspace the API read the list in, which a named call carries.
        let list_workspace = envelope
            .get("scope")
            .and_then(|scope| scope.get("workspace_id"));
        for (index, node) in items.iter().enumerate() {
            // The `offset` at which the list starts with this row.
            let row_offset = usize::try_from(offset.unwrap_or(0).max(0)).unwrap_or(0) + index;
            let title = extract_display_title(node);
            let status = one_line(decision_str(node, &["status"]).unwrap_or("unknown"));
            let freshness = one_line(decision_str(node, &["freshness"]).unwrap_or("unknown"));
            let category = one_line(decision_str(node, &["category"]).unwrap_or("none"));
            let id = one_line(
                decision_str(node, &["id", "node_id", "decision_id"]).unwrap_or("unknown"),
            );
            let tag = super::linked_workspaces::label_with_workspace("DECISION", node);
            text.push_str(&format!(
                "{}. [{tag}] {title} — status={status} freshness={freshness} category={category} id={id}\n",
                index + 1
            ));
            if let Some(content) = node
                .get("content")
                .or_else(|| node.get("details"))
                .or_else(|| node.get("description"))
                .and_then(Value::as_str)
            {
                // `get_node` prints a node's `details`: its call is named
                // only when that is the field shown here.
                let text_is_details =
                    node.get("content").is_none() && node.get("details").is_some();
                let shown = answer.show(
                    content,
                    OneLine::Collapsed,
                    ReadCall::for_decision_row(node, list_workspace, text_is_details),
                    Some(row_offset),
                );
                if let Some(body) = shown.text {
                    text.push_str(&format!("   {body}\n"));
                }
                if let Some(marker) = shown.marker {
                    text.push_str(&format!("   {marker}\n"));
                }
            }
            if let Some(rationale) = node
                .get("structured")
                .and_then(|value| value.get("rationale"))
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            {
                // `get_node` says why a decision was made.
                let shown = answer.show(
                    rationale,
                    OneLine::LineFeedsAsSpaces,
                    ReadCall::for_decision_row(node, list_workspace, true),
                    Some(row_offset),
                );
                match (shown.text, shown.marker) {
                    (Some(body), marker) => {
                        text.push_str(&format!("   rationale: {body}\n"));
                        if let Some(marker) = marker {
                            text.push_str(&format!("   {marker}\n"));
                        }
                    }
                    (None, Some(marker)) => text.push_str(&format!("   rationale: {marker}\n")),
                    (None, None) => {}
                }
            }
            // The options by name; the record says why each was rejected.
            let turned_down: Vec<&str> = DecisionReason::of(node)
                .turned_down
                .into_iter()
                .map(|(option, _)| option)
                .collect();
            if !turned_down.is_empty() {
                text.push_str(&format!(
                    "   turned down: {}\n",
                    cut_line(&turned_down.join("; "), TURNED_DOWN_CHARS)
                ));
            }
            if let Some(conflict) = possible_conflict_line(node) {
                text.push_str(&format!("   {conflict}\n"));
            }
            let mut links = Vec::new();
            if let Some(value) = decision_str(node, &["superseded_by"]) {
                links.push(format!("superseded_by={value}"));
            }
            if let Some(value) = decision_str(node, &["supersedes"]) {
                links.push(format!("supersedes={value}"));
            }
            if let Some(value) = decision_str(node, &["source"]) {
                links.push(format!("source={value}"));
            }
            if let Some(score) = node.get("rank_score").and_then(Value::as_f64) {
                links.push(format!("rank_score={score:.2}"));
            }
            if !links.is_empty() {
                text.push_str(&format!("   {}\n", links.join(" ")));
            }
            let created_at = node
                .get("created_at")
                .or_else(|| node.get("createdAt"))
                .or_else(|| node.get("timestamp"))
                .or_else(|| node.get("date"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            text.push_str(&format!("   Created: {created_at}\n\n"));
        }
        if let Some(next_offset) = envelope.get("next_offset").and_then(Value::as_u64) {
            text.push_str(&format!(
                "Next offset: {next_offset} (pass offset={next_offset} to continue).\n"
            ));
        }
    }
    text.push_str(&render_degraded_lines(envelope));
    if let Some(footer) = super::linked_workspaces::linked_footer(envelope) {
        text.push_str(&format!("\n{footer}\n"));
    }
    text
}

// ============================================================================
// Typed decision create / actions (shared by memory() and session(capture))
// ============================================================================

/// Input for `memory(action="create_decision")` and the structured route of
/// `session(action="capture", event_type="decision")`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateDecisionInput {
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub title: String,
    pub content: Option<String>,
    pub rationale: Option<String>,
    /// Strings or `{option, rejected_reason}` objects.
    pub alternatives: Option<Vec<Value>>,
    pub scope: Option<String>,
    pub confidence: Option<f64>,
    /// Decision id or lookup text of the decision this one replaces.
    pub supersedes: Option<String>,
    pub category: Option<String>,
    pub tags: Option<Vec<String>>,
    pub session_id: Option<String>,
    /// Passed to the API only when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_personal: Option<bool>,
}

/// Input for `memory(action="decision_action")`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DecisionActionInput {
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    /// Decision id or lookup text.
    pub decision_id: String,
    /// One of [`mcp_client::DECISION_ACTIONS`].
    pub decision_action: String,
    /// Successor decision id or lookup text (supersede / choose_successor).
    pub successor_id: Option<String>,
    pub reason: Option<String>,
    /// Title for a successor created inline by the server.
    pub title: Option<String>,
    /// `kept` / `broken`: the pull request the work is in.
    pub url: Option<String>,
}

/// True when any typed decision field is present, which routes a plain
/// `capture(event_type="decision")` to the typed create endpoint.
pub fn has_structured_decision_fields(
    rationale: Option<&str>,
    alternatives: Option<&[Value]>,
    scope: Option<&str>,
    confidence: Option<f64>,
) -> bool {
    rationale
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
        || alternatives.is_some_and(|value| !value.is_empty())
        || scope.map(str::trim).is_some_and(|value| !value.is_empty())
        || confidence.is_some()
}

fn normalize_alternatives(raw: &[Value]) -> Vec<Value> {
    raw.iter()
        .filter_map(|entry| match entry {
            Value::String(option) => {
                let option = option.trim();
                (!option.is_empty()).then(|| serde_json::json!({ "option": option }))
            }
            Value::Object(_) => Some(entry.clone()),
            _ => None,
        })
        .collect()
}

fn compose_decision_content(
    content: &str,
    rationale: Option<&str>,
    alternatives: &[Value],
    scope: Option<&str>,
    confidence: Option<f64>,
) -> String {
    let mut text = content.trim().to_string();
    if let Some(rationale) = rationale.map(str::trim).filter(|value| !value.is_empty()) {
        text.push_str(&format!("\n\n### Rationale\n{rationale}"));
    }
    if !alternatives.is_empty() {
        text.push_str("\n\n### Alternatives considered");
        for alternative in alternatives {
            let option = alternative
                .get("option")
                .and_then(Value::as_str)
                .unwrap_or("(unnamed)");
            match alternative.get("rejected_reason").and_then(Value::as_str) {
                Some(reason) if !reason.trim().is_empty() => {
                    text.push_str(&format!("\n- {option} — rejected: {reason}"))
                }
                _ => text.push_str(&format!("\n- {option}")),
            }
        }
    }
    if let Some(scope) = scope.map(str::trim).filter(|value| !value.is_empty()) {
        text.push_str(&format!("\n\n**Scope:** {scope}"));
    }
    if let Some(confidence) = confidence {
        text.push_str(&format!("\n**Confidence:** {confidence}"));
    }
    text
}

/// How exact a decision reference must be for a lifecycle action. Supersede,
/// choose_successor and invalidate retire the decision (the API marks it
/// superseded); dispute and verify stamp a review status on it. An action this
/// server does not know is treated as retiring.
fn decision_lookup_action(action: &str) -> LookupAction {
    match action {
        "verify" => LookupAction::edit("verified"),
        "dispute" => LookupAction::edit("disputed"),
        "kept" | "broken" => LookupAction::edit("reported on"),
        "invalidate" => LookupAction::retire("invalidated"),
        "supersede" | "choose_successor" => LookupAction::SUPERSEDE,
        _ => LookupAction::retire("changed"),
    }
}

/// Resolve a decision reference (an id or a title) against the typed
/// decisions listing (all statuses). `retry` is the call to repeat with an id.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_decision_id(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    argument: &str,
    lookup: &str,
    action: LookupAction,
    retry: &str,
    hint: Option<&str>,
) -> Result<Lookup> {
    let lookup = lookup.trim();
    if let Ok(id) = Uuid::parse_str(lookup) {
        return Ok(Lookup::Found(lookup::Found::by_id(id)));
    }
    if lookup.is_empty() {
        return Err(Error::Validation("decision_id is required".to_string()));
    }
    let envelope = client
        .list_decisions_envelope(mcp_client::ListDecisionsParams {
            workspace_id,
            project_id,
            // The API filters by title; the start of an id is matched here,
            // among the decisions listed for the caller.
            query: lookup::title_query(lookup).map(str::to_string),
            status: Some("all".to_string()),
            limit: Some(if lookup::id_prefix(lookup).is_some() {
                100
            } else {
                25
            }),
            ..Default::default()
        })
        .await?;
    let items = envelope
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    lookup::resolve_reference(
        &LookupContext {
            kind: DECISIONS,
            action,
            retry,
            hint,
            argument,
            listing: "memory(action=\"decisions\", status=\"all\")",
        },
        lookup,
        &lookup::candidates_from_items(items, DECISION_TITLE_FIELDS),
    )
}

/// The visibility the API stored for a decision it just created, when its
/// answer says so (on the answer itself or on the decision inside it). The
/// value asked for is never echoed in its place: an answer that does not say
/// gets no line.
fn stored_decision_visibility_line(result: &Value) -> Option<&'static str> {
    result
        .get("is_personal")
        .and_then(Value::as_bool)
        .or_else(|| {
            result
                .pointer("/decision/is_personal")
                .and_then(Value::as_bool)
        })
        .map(crate::domains::account_mode::visibility_line)
}

/// Create a typed decision (`POST /memory/decisions`). When the server
/// answers 404 the decision is stored as a decision event through
/// `/memory/events` with the structured fields kept in `provenance`, and the
/// tool text says so with a `[PARTIAL]` line.
pub async fn execute_create_decision(
    client: &ContextStreamClient,
    session: &mcp_session::SessionManager,
    input: CreateDecisionInput,
) -> Result<ToolResult> {
    let title = input.title.trim().to_string();
    if title.is_empty() {
        return Err(Error::Validation("title is required".to_string()));
    }
    let content = input
        .content
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            input
                .rationale
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| Error::Validation("content (or rationale) is required".to_string()))?
        .to_string();

    let scope = resolve_write_scope(
        client,
        session,
        input.workspace_id.as_deref(),
        input.project_id.as_deref(),
    )
    .await?;

    let alternatives = input
        .alternatives
        .as_deref()
        .map(normalize_alternatives)
        .filter(|list| !list.is_empty());
    let supersedes = match input
        .supersedes
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(lookup) => match resolve_decision_id(
            client,
            scope.workspace_id,
            scope.project_id,
            "supersedes",
            lookup,
            LookupAction::SUPERSEDE,
            "memory(action=\"create_decision\", supersedes=\"<id>\")",
            Some("The new decision was not recorded."),
        )
        .await?
        {
            Lookup::Found(found) => Some(found.id),
            Lookup::Candidates(candidates) => return Ok(candidates),
        },
        None => None,
    };
    let decision_scope = input
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let params = mcp_client::CreateDecisionParams {
        workspace_id: scope.workspace_id,
        project_id: scope.project_id,
        title: title.clone(),
        content: content.clone(),
        rationale: input.rationale.clone(),
        alternatives: alternatives.clone(),
        scope: decision_scope.clone(),
        confidence: input.confidence,
        supersedes,
        category: input.category.clone(),
        tags: input.tags.clone(),
        session_id: input.session_id.clone(),
        is_personal: input.is_personal,
    };

    match client.create_decision(params).await {
        Ok(mut result) => {
            ensure_write_answered(&result, "decision")?;
            let id = result
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let mut extras = Vec::new();
            if let Some(node_id) = result.get("node_id").and_then(Value::as_str) {
                extras.push(format!("node_id: {node_id}"));
            }
            if let Some(event_id) = result.get("event_id").and_then(Value::as_str) {
                extras.push(format!("event_id: {event_id}"));
            }
            let deduplicated = result
                .get("deduplicated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut text = format!("Decision recorded: {title} (id: {id}");
            if !extras.is_empty() {
                text.push_str(&format!(", {}", extras.join(", ")));
            }
            text.push(')');
            if deduplicated {
                text.push_str(" — deduplicated against an existing decision");
            }
            text.push_str(".\nProgress: completed.");
            if let Some(visibility) = stored_decision_visibility_line(&result) {
                text.push('\n');
                text.push_str(visibility);
            }
            let conflict_check_notice =
                crate::domains::grounding::decision_conflict_check_notice(&result);
            if let Some((_, notice)) = conflict_check_notice {
                text.push('\n');
                text.push_str(notice);
            }
            for line in [
                possible_conflict_line(result.get("decision").unwrap_or(&result)),
                replaced_decision_line(&result, supersedes),
            ]
            .into_iter()
            .flatten()
            {
                text.push('\n');
                text.push_str(&line);
            }
            if let Some(obj) = result.as_object_mut() {
                obj.insert(
                    "operation_status".to_string(),
                    if let Some((check_state, _)) = conflict_check_notice {
                        serde_json::json!({
                            "operation": "create_decision",
                            "state": "completed",
                            "conflict_check": check_state
                        })
                    } else {
                        serde_json::json!({"operation": "create_decision", "state": "completed"})
                    },
                );
            }
            let mut output = ToolResult::with_structured(text, result);
            if let Some(note) = scope.note {
                output = output.with_prefix(format!("{note}\n"));
            }
            Ok(output)
        }
        Err(err) if is_not_found_error(&err) => {
            let alternatives_list = alternatives.clone().unwrap_or_default();
            let composed = compose_decision_content(
                &content,
                input.rationale.as_deref(),
                &alternatives_list,
                decision_scope.as_deref(),
                input.confidence,
            );
            let structured = serde_json::json!({
                "rationale": input.rationale,
                "alternatives": alternatives,
                "scope": decision_scope,
                "confidence": input.confidence,
                "supersedes": supersedes,
                "category": input.category,
            });
            // The event keeps the structured fields in its provenance, as
            // before, and carries the reason where every captured event
            // does: metadata.decision.
            let capture = client
                .session_capture_with_reason(
                    SessionCaptureParams {
                        workspace_id: scope.workspace_id,
                        project_id: scope.project_id,
                        event_type: Some("decision".to_string()),
                        title: title.clone(),
                        content: composed,
                        tags: input.tags.clone(),
                        session_id: input.session_id.clone(),
                        provenance: Some(serde_json::json!({
                            "source": "create_decision_fallback",
                            "structured": structured,
                        })),
                        is_personal: input.is_personal,
                        ..Default::default()
                    },
                    mcp_client::CaptureReason::new(input.rationale.clone(), alternatives.clone()),
                )
                .await?;
            ensure_write_answered(&capture, "decision")?;
            let event_id = capture
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let mut text = format!(
                "Decision recorded as a memory event: {title} (ID: {event_id}).\n[PARTIAL] typed decision endpoint unavailable (404 on POST /memory/decisions); stored via /memory/events with the structured fields in provenance.\nProgress: completed."
            );
            if let Some(visibility) = stored_decision_visibility_line(&capture) {
                text.push('\n');
                text.push_str(visibility);
            }
            let structured = serde_json::json!({
                "id": event_id,
                "event_id": event_id,
                "node_id": Value::Null,
                "deduplicated": false,
                "fallback": "memory_events",
                "degraded": [{
                    "source": "decisions_create",
                    "detail": "POST /memory/decisions returned 404; decision stored as a memory event"
                }],
                "raw": capture,
                "operation_status": {"operation": "create_decision", "state": "completed"},
            });
            let mut output = ToolResult::with_structured(text, structured);
            if let Some(note) = scope.note {
                output = output.with_prefix(format!("{note}\n"));
            }
            Ok(output)
        }
        Err(err) => Err(err),
    }
}

/// Apply a lifecycle action to a decision (`POST /memory/decisions/:id/actions`).
///
/// Only `supersede` with a successor has an events-era fallback
/// (`/memory/nodes/:id/supersede`); every other action fails honestly when
/// the typed endpoint is absent.
pub async fn execute_decision_action(
    client: &ContextStreamClient,
    session: &mcp_session::SessionManager,
    input: DecisionActionInput,
) -> Result<ToolResult> {
    let action = input.decision_action.trim().to_ascii_lowercase();
    if !mcp_client::DECISION_ACTIONS.contains(&action.as_str()) {
        return Err(Error::Validation(format!(
            "Invalid decision_action '{}'. Use one of: {}",
            input.decision_action,
            mcp_client::DECISION_ACTIONS.join(", ")
        )));
    }
    let scope = resolve_read_scope(
        client,
        session,
        input.workspace_id.as_deref(),
        input.project_id.as_deref(),
    )
    .await?;
    let lookup_action = decision_lookup_action(&action);
    let target = match resolve_decision_id(
        client,
        scope.workspace_id,
        scope.project_id,
        "decision_id",
        &input.decision_id,
        lookup_action,
        &format!(
            "memory(action=\"decision_action\", decision_action=\"{action}\", decision_id=\"<id>\")"
        ),
        None,
    )
    .await?
    {
        Lookup::Found(found) => found,
        Lookup::Candidates(candidates) => return Ok(candidates),
    };
    let decision_id = target.id;
    if mcp_client::DECISION_REPORTS.contains(&action.as_str()) {
        let said = |text: &Option<String>| {
            text.as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let answer = client
            .report_decision_check(
                decision_id,
                action == "kept",
                said(&input.reason).as_deref(),
                crate::client_identity::current_client_name().as_deref(),
                said(&input.url).as_deref(),
            )
            .await
            .map_err(|error| match error {
                error if is_not_found_error(&error) => Error::Validation(format!(
                    "Nothing was reported: this server takes no reports on decisions yet, or the decision {decision_id} is gone."
                )),
                error => error,
            })?;
        let mut text = String::new();
        if let Some(note) = target.note.as_deref() {
            text.push_str(note);
            text.push('\n');
        }
        let many = |key: &str| answer.get(key).and_then(Value::as_i64).unwrap_or(0);
        text.push_str(&format!(
            "[DECISION_ACTION] {action} reported (id={decision_id}). Reported so far: kept {}, broken {}. The decision itself is unchanged.",
            many("kept"),
            many("broken"),
        ));
        let mut output = ToolResult::with_structured(text, answer);
        if let Some(note) = scope.note {
            output = output.with_prefix(format!("{note}\n"));
        }
        return Ok(output);
    }
    let successor = match input
        .successor_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(lookup) => match resolve_decision_id(
            client,
            scope.workspace_id,
            scope.project_id,
            "successor_id",
            lookup,
            lookup_action,
            &format!(
                "memory(action=\"decision_action\", decision_action=\"{action}\", decision_id=\"{decision_id}\", successor_id=\"<id>\")"
            ),
            None,
        )
        .await?
        {
            Lookup::Found(found) => Some(found.id),
            Lookup::Candidates(candidates) => return Ok(candidates),
        },
        None => None,
    };
    if matches!(action.as_str(), "supersede" | "choose_successor")
        && successor.is_none()
        && input
            .title
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        return Err(Error::Validation(format!(
            "successor_id (or title for a new successor) is required for decision_action=\"{action}\""
        )));
    }

    let mut text = String::new();
    if let Some(note) = target.note.as_deref() {
        text.push_str(note);
        text.push('\n');
    }
    let params = mcp_client::DecisionActionParams {
        action: action.clone(),
        successor_id: successor,
        reason: input.reason.clone(),
        title: input.title.clone(),
    };
    match client.decision_action(decision_id, params).await {
        Ok(mut result) => {
            text.push_str(&decision_action_line(&action, decision_id, &result));
            if let Some(successor) = successor {
                text.push_str(&format!("   successor={successor}\n"));
            }
            text.push_str(&render_degraded_lines(&result));
            target.annotate(&mut result);
            let mut output = ToolResult::with_structured(text.trim_end().to_string(), result);
            if let Some(note) = scope.note {
                output = output.with_prefix(format!("{note}\n"));
            }
            Ok(output)
        }
        Err(err) if is_not_found_error(&err) => {
            if action == "supersede" {
                if let Some(successor) = successor {
                    let linked = client
                        .link_node_superseded_by(decision_id, successor)
                        .await?;
                    text.push_str(&format!(
                        "[DECISION_ACTION] supersede applied via /memory/nodes/{decision_id}/supersede — {decision_id} → {successor}\n[PARTIAL] typed decision actions unavailable (404 on POST /memory/decisions/{decision_id}/actions); only the supersede link was written, status/freshness were not updated."
                    ));
                    let structured = serde_json::json!({
                        "applied": true,
                        "action": action,
                        "decision_id": decision_id,
                        "successor_id": successor,
                        "fallback": "memory_nodes_supersede",
                        "degraded": [{
                            "source": "decision_actions",
                            "detail": "POST /memory/decisions/:id/actions returned 404; used /memory/nodes/:id/supersede"
                        }],
                        "raw": linked,
                    });
                    return Ok(ToolResult::with_structured(text, structured));
                }
            }
            Err(Error::Validation(format!(
                "decision_action \"{action}\" needs the typed decisions endpoint (POST /memory/decisions/{decision_id}/actions), which this server does not expose (404). No fallback exists for this action; nothing was changed."
            )))
        }
        Err(err) => Err(err),
    }
}

/// Memory decisions tool handler.
pub struct MemoryDecisionsTool {
    client: ContextStreamClient,
    session: Arc<mcp_session::SessionManager>,
    atlas_layer: mcp_types::atlas_layer::AtlasLayer,
}

impl MemoryDecisionsTool {
    pub fn new(client: ContextStreamClient) -> Self {
        Self::with_session(
            client.clone(),
            Arc::new(mcp_session::SessionManager::new(
                client,
                mcp_types::config::Config::default(),
            )),
        )
    }

    pub fn with_session(
        client: ContextStreamClient,
        session: Arc<mcp_session::SessionManager>,
    ) -> Self {
        Self::with_session_and_atlas(client, session, mcp_types::atlas_layer::noop_layer())
    }

    pub fn with_session_and_atlas(
        client: ContextStreamClient,
        session: Arc<mcp_session::SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    ) -> Self {
        Self {
            client,
            session,
            atlas_layer,
        }
    }
}

#[async_trait]
impl ToolHandler for MemoryDecisionsTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let input: MemoryDecisionsInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;

        let scope = resolve_read_scope(
            &self.client,
            self.session.as_ref(),
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
        )
        .await?;

        if scope.workspace_id.is_none() {
            let mut text = String::from(
                "⚠️ [SETUP_REQUIRED] Decisions cannot be loaded because ContextStream has no resolved workspace_id.",
            );
            text.push_str(
                "\nRun `init(folder_path=\"/absolute/path/to/project\")` and reuse the returned `workspace_id`; if init reports a stale or inaccessible workspace, check workspace access or pass `workspace_id` explicitly.",
            );
            if let Some(note) = scope.note.as_deref() {
                text.push('\n');
                text.push_str(note);
            }

            let structured = serde_json::json!({
                "setup_required": true,
                "workspace_id": null,
                "project_id": scope.project_id,
                "query": input.query,
                "category": input.category,
                "limit": input.limit.or(Some(50)),
                "summary": "Decisions setup required",
                "scope_recovery_note": scope.note,
            });
            return Ok(ToolResult::with_structured(text, structured));
        }

        let sort = normalize_decision_sort(input.sort.as_deref())?;
        let status = normalize_decision_status(input.status.as_deref())?;
        let offset = input.offset.filter(|value| *value > 0);
        let limit = input.limit.or(Some(50));
        // The DecisionsHot warm cache folds (workspace, project, query) only;
        // any typed filter bypasses it so a filtered call never serves a
        // differently-filtered payload.
        let cacheable = input.category.is_none()
            && input.since.is_none()
            && input.source.is_none()
            && offset.is_none()
            && sort.is_none()
            && status.is_none();

        let narrowed = input.category.is_some()
            || input.since.is_some()
            || input
                .query
                .as_deref()
                .is_some_and(|query| !query.trim().is_empty());
        let query_clone = input.query.clone();
        let user_scope_token = super::atlas_warm_cache::current_user_scope_token();
        let cached_response = match (cacheable, scope.workspace_id) {
            (true, Some(ws)) => {
                let scope_obj = mcp_types::atlas_layer::AtlasFederationScope {
                    workspace_id: ws,
                    project_id: scope.project_id,
                    scope_hash: super::atlas_warm_cache::scope_hash_for_decisions_hot(
                        ws,
                        user_scope_token.as_deref(),
                        scope.project_id,
                        query_clone.as_deref(),
                    ),
                    user_scope: user_scope_token.clone(),
                };
                super::atlas_warm_cache::try_lookup(
                    &self.atlas_layer,
                    mcp_types::atlas_layer::AtlasWarmCacheKind::DecisionsHot,
                    scope_obj,
                    150, // primary baseline ms
                )
                .await
            }
            _ => None,
        };
        let envelope = if let Some(bundle) = cached_response {
            mcp_client::normalize_decisions_envelope(bundle.payload, sort.as_deref())
        } else {
            let params = mcp_client::ListDecisionsParams {
                workspace_id: scope.workspace_id,
                project_id: scope.project_id,
                query: input.query.clone(),
                category: input.category.clone(),
                sort: sort.clone(),
                status: status.clone(),
                since: input.since.clone(),
                offset,
                limit,
                source: input.source.clone(),
            };
            let envelope = self.client.list_decisions_envelope(params).await?;
            if let (true, Some(ws)) = (cacheable, scope.workspace_id) {
                let scope_obj = mcp_types::atlas_layer::AtlasFederationScope {
                    workspace_id: ws,
                    project_id: scope.project_id,
                    scope_hash: super::atlas_warm_cache::scope_hash_for_decisions_hot(
                        ws,
                        user_scope_token.as_deref(),
                        scope.project_id,
                        query_clone.as_deref(),
                    ),
                    user_scope: user_scope_token.clone(),
                };
                super::atlas_warm_cache::put_in_background(
                    self.atlas_layer.clone(),
                    mcp_types::atlas_layer::AtlasWarmCacheKind::DecisionsHot,
                    scope_obj,
                    envelope.clone(),
                );
            }
            envelope
        };

        let mut text =
            render_decisions_envelope(&envelope, sort.as_deref(), status.as_deref(), offset);
        // A query or filter that matches nothing is not an empty log.
        if narrowed {
            text = text.replacen(
                "No decisions recorded yet",
                "No decisions match this search",
                1,
            );
        }
        let mut output = ToolResult::with_structured(text, envelope);
        if let Some(note) = scope.note.as_deref() {
            output = output.with_prefix(format!("{}\n", note));
        }
        Ok(output)
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "memory_decisions".to_string(),
            title: "List Decisions".to_string(),
            description: "List recorded architectural and design decisions.".to_string(),
            category: ToolCategory::Memory,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .description("List decisions (typed decisions.v1 envelope)")
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .string("query", "Optional search query to filter decisions", false)
            .string("category", "Optional category filter", false)
            .string_enum("sort", "recency or relevance", DECISION_SORTS, false)
            .string_enum(
                "status",
                "active (default), superseded, disputed, verified, or all",
                DECISION_STATUSES,
                false,
            )
            .string("since", "ISO-8601 lower bound on decision time", false)
            .integer("offset", "Pagination offset", false)
            .integer("limit", "Maximum results", false)
            .build()
    }
}

// ============================================================================
// Unified Memory Tool
// ============================================================================

/// Valid event types for memory. Extended in the Phase 3 taxonomy expansion
/// with recurring-signal + product/design event types: `standup`,
/// `status_update`, `question`, `approval`, `feedback` (customer-facing —
/// distinct from internal `frustration`), `discovery`, `achievement`.
pub(crate) const VALID_EVENT_TYPES: &[&str] = &[
    "decision",
    "preference",
    "insight",
    "uncategorized",
    "note",
    "general",
    "manual_note",
    "implementation",
    "operation",
    "command_execution",
    "file_operation",
    "task",
    "bug",
    "feature",
    "correction",
    "lesson",
    "warning",
    "frustration",
    "conversation",
    "session_snapshot",
    "standup",
    "status_update",
    "question",
    "approval",
    "feedback",
    "discovery",
    "achievement",
];

/// Refuses a doc, event or diagram type or a todo priority outside the advertised enum on the
/// actions that store it, and spells an accepted one the way the enum does
/// (#350). What a list is filtered by is checked in [`super::list_filters`].
fn check_stored_types(action: &str, input: &mut MemoryInput) -> Result<()> {
    use crate::input_shape::enum_argument;
    match action {
        "create_doc" | "update_doc" => {
            input.doc_type = enum_argument("doc_type", input.doc_type.take(), VALID_DOC_TYPES)
                .map_err(Error::Validation)?;
        }
        "create_event" | "update_event"
            if !input
                .event_type
                .as_deref()
                .is_some_and(is_reserved_plan_event_type) =>
        {
            input.event_type =
                enum_argument("event_type", input.event_type.take(), VALID_EVENT_TYPES)
                    .map_err(Error::Validation)?;
        }
        "create_todo" | "update_todo" => {
            input.todo_priority = enum_argument(
                "todo_priority",
                input.todo_priority.take(),
                VALID_TODO_PRIORITIES,
            )
            .map_err(Error::Validation)?;
        }
        "create_diagram" | "update_diagram" => {
            input.diagram_type = enum_argument(
                "diagram_type",
                input.diagram_type.take(),
                VALID_DIAGRAM_TYPES,
            )
            .map_err(Error::Validation)?;
        }
        _ => {}
    }
    Ok(())
}

fn is_reserved_plan_event_type(event_type: &str) -> bool {
    event_type.trim().eq_ignore_ascii_case("plan")
}

fn reserved_plan_event_error() -> Error {
    Error::Validation(
        "event_type=\"plan\" is reserved for session(action=\"capture_plan\"). Do not save plans as memory events; use capture_plan with detailed steps and linked tasks."
            .to_string(),
    )
}

/// Valid task statuses.
pub(super) const VALID_TASK_STATUSES: &[&str] = &[
    "pending",
    "in_progress",
    "completed",
    "blocked",
    "cancelled",
];

fn require_explicit_task_workspace(raw_workspace_id: Option<&str>) -> Result<()> {
    if raw_workspace_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some()
    {
        return Ok(());
    }

    Err(Error::Validation(
        "workspace_id is required for every memory task action. Reuse the exact workspace_id returned by init/context and pass it explicitly; do not rely on implicit session scope."
            .to_string(),
    ))
}

/// Valid todo priorities.
pub(super) const VALID_TODO_PRIORITIES: &[&str] = &["low", "medium", "high", "urgent"];

/// Valid diagram types.
pub(super) const VALID_DIAGRAM_TYPES: &[&str] = &[
    "flowchart",
    "sequence",
    "class",
    "er",
    "gantt",
    "mindmap",
    "pie",
    "other",
];

fn diagram_types_help_suffix() -> &'static str {
    "Diagram types: flowchart (process or decision flow), sequence (service/API interactions), class (object model), er (database entities and relationships), gantt (timeline), mindmap (ideas and taxonomy), pie (distribution), other. Examples: flowchart for ingest pipelines, sequence for MCP/API request handoffs, class for domain models, er for Postgres schemas, gantt for release plans, mindmap for discovery notes, pie for usage mix."
}

/// Valid doc types. Extended across Phase 1-4 of the taxonomy expansion:
/// - Phase 1: `runbook`
/// - Phase 2 (eng/SRE): `adr`, `rfc`, `postmortem`, `retro`, `release_notes`,
///   `playbook`
/// - Phase 3 (product/design): `prd`, `user_story`, `persona`, `interview`,
///   `design_spec`, `critique`, `glossary`
/// - Phase 4 (long tail): `oncall_schedule`, `slo`, `q_and_a`, `changelog`,
///   `style_guide`
pub(super) const VALID_DOC_TYPES: &[&str] = &[
    "roadmap",
    "spec",
    "runbook",
    "adr",
    "rfc",
    "postmortem",
    "retro",
    "release_notes",
    "playbook",
    "prd",
    "user_story",
    "persona",
    "interview",
    "design_spec",
    "critique",
    "glossary",
    "oncall_schedule",
    "slo",
    "q_and_a",
    "changelog",
    "style_guide",
    "general",
];

/// Input for the unified memory tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryInput {
    pub action: String,
    // Common fields
    pub query: Option<String>,
    pub scope: Option<String>,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub target_project: Option<String>,
    pub limit: Option<i64>,
    // Node fields
    pub node_type: Option<String>,
    pub node_id: Option<String>,
    pub title: Option<String>,
    pub content: Option<String>,
    /// update_doc: patch operations applied to the current content instead
    /// of a full `content` replacement.
    #[serde(default)]
    pub ops: Option<Vec<super::doc_ops::DocPatchOp>>,
    // Event fields
    pub event_type: Option<String>,
    pub event_id: Option<String>,
    /// Bulk delete: for delete_node/delete_event, remove ALL exact (id or
    /// exact-title) matches of node_id/event_id in one call.
    #[serde(default)]
    pub delete_all: Option<bool>,
    pub metadata: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub events: Option<Vec<Value>>,
    // Node supersede fields
    pub new_content: Option<String>,
    pub reason: Option<String>,
    // Decision fields (decisions / create_decision / decision_action)
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub offset: Option<i64>,
    /// get_doc: how many characters of the content to show (#384).
    #[serde(default)]
    pub max_chars: Option<i64>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub rationale: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub alternatives: Option<Vec<Value>>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub supersedes: Option<String>,
    #[serde(default)]
    pub decision_id: Option<String>,
    #[serde(default)]
    pub decision_action: Option<String>,
    #[serde(default)]
    pub successor_id: Option<String>,
    /// decision_action=kept or broken: the pull request the work is in.
    #[serde(default)]
    pub url: Option<String>,
    // Task fields
    pub task_id: Option<String>,
    pub description: Option<String>,
    pub priority: Option<String>,
    pub task_status: Option<String>,
    pub plan_id: Option<String>,
    pub plan_step_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub tags: Option<Vec<String>>,
    pub blocked_reason: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub code_refs: Option<Vec<serde_json::Value>>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub task_ids: Option<Vec<String>>,
    pub order: Option<i64>,
    // Todo fields
    pub todo_id: Option<String>,
    pub todo_priority: Option<String>,
    pub todo_status: Option<String>,
    pub due_at: Option<String>,
    pub clear_due_at: Option<bool>,
    pub created_after: Option<String>,
    pub created_before: Option<String>,
    pub updated_after: Option<String>,
    pub updated_before: Option<String>,
    pub due_after: Option<String>,
    pub due_before: Option<String>,
    pub completed_after: Option<String>,
    pub completed_before: Option<String>,
    // Diagram fields
    pub diagram_id: Option<String>,
    pub diagram_type: Option<String>,
    // Doc fields
    pub doc_id: Option<String>,
    pub doc_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub milestones: Option<Vec<Value>>,
    // Transcript fields
    pub transcript_id: Option<String>,
    pub session_id: Option<String>,
    pub client_name: Option<String>,
    pub started_after: Option<String>,
    pub started_before: Option<String>,
    // Personal flag
    pub is_personal: Option<bool>,
}

/// Unified memory tool handler.
pub struct MemoryTool {
    client: ContextStreamClient,
    session: Arc<mcp_session::SessionManager>,
    /// Legacy no-op compatibility layer for `action="search_archive"`.
    atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
}

fn status_only_task_update(params: &UpdateTaskParams) -> Option<&str> {
    params.status.as_deref().filter(|_| {
        params.title.is_none()
            && params.description.is_none()
            && params.content.is_none()
            && params.priority.is_none()
            && params.plan_id.is_none()
            && params.order.is_none()
            && params.code_refs.is_none()
            && params.tags.is_none()
            && params.blocked_reason.is_none()
            && params.due_at.is_none()
            && params.clear_due_at.is_none()
    })
}

fn task_status_from_result(result: &Value) -> Option<&str> {
    result
        .get("status")
        .or_else(|| result.get("task").and_then(|task| task.get("status")))
        .or_else(|| result.get("data").and_then(|data| data.get("status")))
        .or_else(|| {
            result
                .get("data")
                .and_then(|data| data.get("task"))
                .and_then(|task| task.get("status"))
        })
        .and_then(Value::as_str)
}

impl MemoryTool {
    /// What `id` is when the getter for `asked` could not find it: another
    /// memory record (a node, an event, a doc, a task, a todo) or a
    /// coordination item or notice, read and shown as its own getter shows it,
    /// with the call that reads it. `None` when it is none of those, or not
    /// the caller's to read.
    ///
    /// Agents carry an id from one surface to another's getter. Of the 32 ids
    /// the API could not find for two accounts on 2026-11-24, 19 named a
    /// record of another kind: coordination items read as nodes, events or
    /// docs (the notices name them `item=<id>`), a node read as an event and a
    /// decision event read as a node. The probes run together, only after a
    /// miss, and only for the read getters: nothing is written to a record of
    /// another kind.
    async fn read_elsewhere(
        &self,
        asked: &MemoryRecord,
        id: Uuid,
        workspace_id: Option<Uuid>,
    ) -> Option<ToolResult> {
        let asked_kind = asked.kind.singular;
        let probe = |kind: &str| asked_kind != kind;
        let id_text = id.to_string();
        let client = &self.client;
        let (task, todo, doc, node, item, notice, event) = tokio::join!(
            async {
                if probe("task") {
                    client.get_task(id).await.ok()
                } else {
                    None
                }
            },
            async {
                if probe("todo") {
                    client.get_todo(id).await.ok()
                } else {
                    None
                }
            },
            async {
                if probe("doc") {
                    client.get_doc(id).await.ok()
                } else {
                    None
                }
            },
            async {
                if probe("node") {
                    client.get_memory_node(id).await.ok()
                } else {
                    None
                }
            },
            async { client.get_coordination_item(id).await.ok() },
            async { client.get_coordination_notice(id, workspace_id).await.ok() },
            // Last: every task is an event too, and the task getter says more.
            async {
                if probe("event") {
                    client.get_memory_event(id).await.ok()
                } else {
                    None
                }
            },
        );
        let (kind, what, call, text, record) = if let Some(record) = task {
            let text = format_task_detail(&record);
            (
                "task",
                "a task",
                format!("memory(action=\"get_task\", task_id=\"{id}\")"),
                text,
                record,
            )
        } else if let Some(record) = todo {
            let text = format_todo_detail(&record);
            (
                "todo",
                "a todo",
                format!("memory(action=\"get_todo\", todo_id=\"{id}\")"),
                text,
                record,
            )
        } else if let Some(mut record) = doc {
            let text = show_doc(&mut record, None, None);
            (
                "doc",
                "a doc",
                format!("memory(action=\"get_doc\", doc_id=\"{id}\")"),
                text,
                record,
            )
        } else if let Some(record) = node {
            let text = format_node_detail(&record);
            (
                "node",
                "a knowledge node",
                format!("memory(action=\"get_node\", node_id=\"{id}\")"),
                text,
                record,
            )
        } else if let Some(record) = item {
            let text = super::coordination::format_item(&record, &id_text);
            (
                "coordination_item",
                "a coordination item",
                format!("coordination(action=\"get\", id=\"{id}\")"),
                text,
                record,
            )
        } else if let Some(record) = notice {
            let text = super::coordination::format_notice(&record, &id_text);
            (
                "coordination_notice",
                "a coordination notice",
                format!("coordination(action=\"get\", id=\"{id}\")"),
                text,
                record,
            )
        } else if let Some(record) = event {
            let text = format_event_detail(&record);
            (
                "event",
                "a memory event",
                format!("memory(action=\"get_event\", event_id=\"{id}\")"),
                text,
                record,
            )
        } else {
            return None;
        };
        let asked_article = if asked_kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
            "an"
        } else {
            "a"
        };
        consume_grounding_memory_tool(&self.session).await;
        Some(ToolResult::with_structured(
            format!(
                "`{id}` is not {asked_article} {asked_kind}: it is {what}, which {call} reads. Here it is.\n\n{text}"
            ),
            serde_json::json!({
                "found": true,
                "asked_kind": asked_kind,
                "kind": kind,
                "read_with": call,
                "record": record,
            }),
        ))
    }
}

impl MemoryTool {
    pub fn new(
        client: ContextStreamClient,
        session: Arc<mcp_session::SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    ) -> Self {
        Self::with_acceleration(
            client,
            session,
            atlas_layer,
            mcp_types::acceleration_layer::noop_acceleration_layer(),
        )
    }

    pub fn with_acceleration(
        client: ContextStreamClient,
        session: Arc<mcp_session::SessionManager>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
        acceleration_layer: mcp_types::acceleration_layer::AccelerationLayer,
    ) -> Self {
        Self {
            client,
            session,
            atlas_layer,
            acceleration_layer,
        }
    }

    async fn resolve_scope_for_input(&self, input: &MemoryInput) -> Result<ResolvedReadScope> {
        resolve_read_scope(
            &self.client,
            self.session.as_ref(),
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
        )
        .await
    }

    /// Fetch an entity type for an explicit workspace (in any account mode) or across
    /// all team workspaces (up to 10) when team mode is active, then merge and sort results.
    async fn fetch_team_entity<F>(
        &self,
        action: &str,
        explicit_workspace_id: Option<Uuid>,
        fetcher: F,
    ) -> Result<serde_json::Value>
    where
        F: Fn(
            ContextStreamClient,
            Uuid,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = mcp_types::Result<serde_json::Value>> + Send>,
        >,
    {
        let mut all_items: Vec<serde_json::Value> = Vec::new();
        let workspaces_searched: usize;
        let mut workspaces_total = 1;
        let mut not_read: Vec<String> = Vec::new();
        let mut most_rows = 0;
        let mut read_in_part = 0;
        let in_part = |result: &Value| usize::from(result.get("looked_through").is_some());

        if let Some(ws_id) = explicit_workspace_id {
            let result = fetcher(self.client.clone(), ws_id).await?;
            read_in_part = in_part(&result);
            if let Some(arr) = extract_collection_array(&result) {
                most_rows = arr.len();
                all_items.extend(arr.iter().cloned());
            }
            workspaces_searched = 1;
        } else {
            if !self.session.team_features_enabled().await {
                return Err(team_mode_required_error(action, true));
            }

            let workspaces = self.client.list_workspaces(None, Some(100)).await?;
            workspaces_total = workspaces.len();
            let mut last_error = None;
            let started = std::time::Instant::now();
            for ws in workspaces.iter().take(10) {
                // Each is asked in turn, and one may take several pages.
                if started.elapsed() > TEAM_LIST_TIME {
                    not_read.push(ws.name.clone());
                    continue;
                }
                let result = match fetcher(self.client.clone(), ws.id).await {
                    Ok(result) => result,
                    Err(error) => {
                        not_read.push(ws.name.clone());
                        last_error = Some(error);
                        continue;
                    }
                };
                read_in_part += in_part(&result);
                most_rows = most_rows.max(extract_collection_array(&result).map_or(0, Vec::len));
                for item in extract_collection_array(&result).into_iter().flatten() {
                    let mut item = item.clone();
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert(
                            "workspace_name".to_string(),
                            serde_json::Value::String(ws.name.clone()),
                        );
                    }
                    all_items.push(item);
                }
            }
            workspaces_searched = workspaces.len().min(10) - not_read.len();
            // Nothing could be read: that is not an empty list.
            if let Some(error) = last_error.filter(|_| workspaces_searched == 0) {
                return Err(error);
            }
        }

        // Sort by updated_at/created_at descending
        all_items.sort_by(|a, b| {
            let date_a = a
                .get("updated_at")
                .or_else(|| a.get("created_at"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let date_b = b
                .get("updated_at")
                .or_else(|| b.get("created_at"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            date_b.cmp(date_a)
        });

        let total = all_items.len();
        Ok(serde_json::json!({
            "items": all_items,
            "total": total,
            "workspaces_searched": workspaces_searched,
            "workspaces_total": workspaces_total,
            "workspaces_not_read": not_read,
            "most_rows_of_a_workspace": most_rows,
            "workspaces_read_in_part": read_in_part,
        }))
    }
}

/// The furthest a team list reaches: each workspace is asked for one page, and
/// the API gives at most this many rows in it.
const TEAM_LIST_MAX: i64 = 100;
/// When a team list asks no further workspace. It names those it left out.
const TEAM_LIST_TIME: Duration = Duration::from_secs(30);
/// Rows a team list shows when an offset is given without a limit.
const TEAM_PAGE: i64 = 20;

/// The team lists merge several workspaces, and the API takes no offset for
/// them, so a later page is the first `offset + limit` rows with the offset
/// skipped here (as `reminder` list does, #459).
fn team_fetch_limit(offset: Option<i64>, limit: Option<i64>) -> Option<i64> {
    match offset.unwrap_or(0) {
        offset if offset > 0 => {
            Some(offset.saturating_add(limit.filter(|limit| *limit > 0).unwrap_or(TEAM_PAGE)))
        }
        _ => limit,
    }
}

fn check_team_page(offset: Option<i64>, limit: Option<i64>) -> Result<()> {
    if offset.unwrap_or(0) > 0
        && team_fetch_limit(offset, limit).is_some_and(|last| last > TEAM_LIST_MAX)
    {
        return Err(Error::Validation(format!(
            "team lists reach the first {TEAM_LIST_MAX} rows (offset + limit at most {TEAM_LIST_MAX}). For more, list one workspace with its own list action and workspace_id."
        )));
    }
    Ok(())
}

fn keep_team_page(result: &mut Value, offset: Option<i64>, limit: Option<i64>) {
    let skip = usize::try_from(offset.unwrap_or(0)).unwrap_or(0);
    if skip == 0 {
        return;
    }
    let page = limit.filter(|limit| *limit > 0).unwrap_or(TEAM_PAGE);
    if let Some(items) = result.get_mut("items").and_then(Value::as_array_mut) {
        items.drain(..skip.min(items.len()));
        items.truncate(usize::try_from(page).unwrap_or(usize::MAX));
    }
    // The rows fetched are not how many there are.
    if let Some(object) = result.as_object_mut() {
        object.remove("total");
    }
}

/// An optional id argument: none, or a UUID. Anything else is refused.
fn optional_id(field: &str, raw: Option<&str>) -> Result<Option<Uuid>> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => Uuid::parse_str(value)
            .map(Some)
            .map_err(|_| Error::Validation(format!("Invalid {field} UUID: {}", one_line(value)))),
    }
}

fn team_mode_required_error(action: &str, supports_workspace_id: bool) -> Error {
    if supports_workspace_id {
        Error::Validation(format!(
            "{action} requires an explicit workspace_id or active team mode. Pass workspace_id to list a workspace's team items in any mode, or switch to team mode with session(action=\"set_account_mode\", account_mode=\"team\")."
        ))
    } else {
        Error::Validation(format!(
            "{action} requires active team mode. Switch to team mode with session(action=\"set_account_mode\", account_mode=\"team\")."
        ))
    }
}

/// Memory reads narrowed by `project_id` (#449). For a project_id that named
/// no project of the workspace they listed the whole workspace or nothing
/// with no word about it, and `search` answered a 409 to retry for ever.
const PROJECT_SCOPED_READ_ACTIONS: &[&str] = &[
    "search",
    "list_nodes",
    "list_events",
    "list_tasks",
    "list_todos",
    "list_diagrams",
    "list_docs",
];

/// A read's project_id that names no project of its workspace is left out,
/// with the note `resolve_read_scope` gives the reads it serves (decisions,
/// recall, lessons), so every read answers a stale id the same way (#449).
async fn drop_unknown_read_project(
    client: &ContextStreamClient,
    mut input: Value,
) -> (Value, Option<String>) {
    let action = input
        .get("action")
        .and_then(Value::as_str)
        .map(|action| action.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !PROJECT_SCOPED_READ_ACTIONS.contains(&action.as_str()) {
        return (input, None);
    }
    let uuid = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id.trim()).ok())
    };
    let Some(project_id) = uuid("project_id") else {
        return (input, None);
    };
    let note = super::scope::unknown_project_note(client, uuid("workspace_id"), project_id).await;
    if note.is_some() {
        if let Some(object) = input.as_object_mut() {
            object.remove("project_id");
        }
    }
    (input, note)
}

/// Routing summary advertised as the tool description (<= 1024 chars).
const MEMORY_TOOL_DESCRIPTION: &str = "Create and change what ContextStream remembers: docs (runbooks, specs, ADRs, RFCs), decisions, tasks, todos, events, knowledge nodes, diagrams, transcripts. ContextStream docs are not on disk, so never look for them with `find` or `grep`; code is found with `search`.\n\nReading: `memory_read` does it without confirmation: search first, then list_docs + get_doc (id or title), or decisions.\n\nElsewhere: plans → session(capture_plan); tickets and handoffs → entity; lessons → session(capture_lesson); bundles → capsule. A task is a light to-do, not a ticket (for a plan's task pass plan_id and plan_step_id).";

/// The complete reference, served by `help(action="reference")`; see
/// [`crate::schema::with_reference_topic`].
pub(crate) const MEMORY_TOOL_REFERENCE: &str = "Persistent memory storage — docs, runbooks, specs, ADRs, RFCs, decisions, lessons, preferences, tasks, todos, knowledge nodes, transcripts. NOT for codebase/file search.\n\n⚠️ FINDING A DOC, RUNBOOK, SPEC, OR ARCHITECTURE NOTE? USE THIS TOOL — NOT `find`, `ls`, `grep`, or filesystem searches. ContextStream docs/runbooks/specs/decisions/lessons live ONLY in this tool's storage (Postgres + indexes), NEVER on disk under ~/.claude, /tmp, or the project tree. If the user mentions 'the doc on X', 'our runbook for Y', 'the design spec', 'the ADR/RFC', 'a postmortem', 'the architecture note', 'why we decided Z' — go through:\n  · memory(action=\"search\", query=\"…\") — hybrid across docs + nodes (try this first when unsure)\n  · memory(action=\"list_docs\", query=\"…\") then memory(action=\"get_doc\", doc_id=\"<id-or-title>\")\n  · memory(action=\"decisions\", query=\"…\") for past architectural decisions\n  · session(action=\"recall\", query=\"…\") if it might be in past-session transcripts\nFalling back to filesystem tools to find a ContextStream doc is wrong — the doc is not on disk.\n\nCodebase / source / files? Use the `search` tool, not memory.\n\nPlans? Use session(action=\"capture_plan\") instead of memory(action=\"create_event\", event_type=\"plan\"). Plan tasks should be created with plan_id, plan_step_id, priority/status, and a short description.\n\nDISTINCT FROM (don't use memory for these):\n· entity(kind=ticket|handoff|incident|release|experiment|goal|key_result|sprint|review|risk|backlog_view) — structured taxonomy entities with their own status timelines and per-kind fields. When the user says 'create a ticket', 'file a bug', 'create a handoff', 'log an incident', 'track this release' — that's `entity`, not memory(create_task).\n· session(action=capture_lesson|capture|recall|capture_plan) — lessons / decisions / snapshots / plans tied to the current session.\n· capsule(...) — portable context bundles for cross-agent handoffs.\n\nThis tool's `create_task` is a lightweight project-tracking todo with priority/status — NOT a 'ticket'. This tool's `create_task` should include plan_id and plan_step_id when the task belongs to a plan. This tool's `create_doc(doc_type=runbook)` is a versioned markdown doc — NOT a 'handoff'.\n\nNode actions: create_node, get_node, update_node, list_nodes, supersede_node (a *_id argument takes an id or a title: get/update take a title that names one record; delete, supersede and complete need an id or the exact title; anything else returns a [CANDIDATES] list and changes nothing). Query actions: search (searches memory nodes and relevant docs together, not code; is_personal=true gives only your private matches, false only the team's, and either reads up to 3 pages of matches, each paid as a search of its own), decisions (typed envelope: query, category, sort=recency|relevance, status=active|superseded|disputed|verified|all, since, offset, limit), timeline, summary. Decision actions: create_decision (title, content, rationale, alternatives, scope, confidence, supersedes, category, tags), decision_action (decision_id or lookup text + decision_action=supersede|dispute|verify|invalidate|choose_successor, successor_id, reason; or decision_action=kept|broken with reason and url, to report whether your work followed the decision, which changes nothing of it). Event actions: create_event, get_event, update_event, list_events, distill_event, import_batch. Task actions: create_task, get_task, update_task, list_tasks, reorder_tasks. Todo actions: create_todo, list_todos, get_todo, update_todo (pass is_personal=true|false to change visibility), complete_todo. Diagram actions: create_diagram, list_diagrams, get_diagram, update_diagram (pass is_personal=true|false to change visibility; diagram_type values: flowchart, sequence, class, er, gantt, mindmap, pie, other — use sequence for API/request flows and er for data models). Doc actions: create_doc, list_docs, get_doc, update_doc (pass is_personal=true|false to change visibility; doc_type values: roadmap, spec, runbook, adr, rfc, postmortem, retro, release_notes, playbook, prd, user_story, persona, interview, design_spec, critique, glossary, oncall_schedule, slo, q_and_a, changelog, style_guide, general — `get_doc` accepts ID or natural-language title query; to change part of a doc, `update_doc` takes ops=[...] (append, prepend, replace_section, str_replace) instead of the whole content), create_roadmap. Transcript actions: list_transcripts, get_transcript, search_transcripts, search_archive. `search_archive` queries the cold storage tier for transcripts past the hot-retention window (remote/hosted deployments only). Team actions: team_tasks, team_todos, team_diagrams, team_docs, team_discussions, team_transcript_topics (pass workspace_id to list a workspace's team items in any account mode, or switch with session(action=\"set_account_mode\", account_mode=\"team\")).";

impl MemoryTool {
    async fn execute_action(&self, input: Value) -> Result<ToolResult> {
        let mut input: MemoryInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        check_stored_types(&input.action.to_ascii_lowercase(), &mut input)?;

        if input
            .project_id
            .as_deref()
            .map(str::trim)
            .map(|value| value.is_empty())
            .unwrap_or(true)
        {
            input.project_id = resolve_target_project_input(
                self.session.as_ref(),
                input.target_project.as_deref(),
            )
            .await?;
        }

        // An id that is not one is refused before anything runs. Dropped, a
        // read answered for the session's scope, a task list for every plan,
        // and a task was saved outside the plan it was meant for.
        optional_id("workspace_id", input.workspace_id.as_deref())?;
        let input_plan_id = optional_id("plan_id", input.plan_id.as_deref())?;
        if input
            .project_id
            .as_deref()
            .is_some_and(|raw| !raw.trim().is_empty() && Uuid::parse_str(raw.trim()).is_err())
        {
            // A project's name is taken for its id, as on writes.
            input.project_id = super::scope::resolve_project_reference(
                &self.client,
                self.session.as_ref(),
                input.workspace_id.as_deref(),
                input.project_id.as_deref(),
            )
            .await?
            .map(|id| id.to_string());
        }

        let state = self.session.state().await;
        let raw_workspace_id = input.workspace_id.clone();
        let raw_project_id = input.project_id.clone();
        let normalized_action = input.action.to_ascii_lowercase();
        // No list filters by tag. Dropped, the filter read as "all of these
        // have the tag" (`search_pages` refuses its own the same way, #458).
        if (normalized_action.starts_with("list_") || normalized_action.starts_with("team_"))
            && input.tags.as_ref().is_some_and(|tags| !tags.is_empty())
        {
            return Err(Error::Validation(format!(
                "{normalized_action} does not filter by tags. Leave tags out, or look for the words with memory(action=\"search\", query=\"...\")."
            )));
        }
        super::list_filters::check(&normalized_action, &mut input)?;
        let explicit_workspace_id = input
            .workspace_id
            .as_ref()
            .and_then(|s| Uuid::parse_str(s).ok());
        let explicit_project_id = input
            .project_id
            .as_ref()
            .and_then(|s| Uuid::parse_str(s).ok());
        // The scope a call leaves out is the one entity, session and the
        // other tools fall back to (`read_scope_defaults`): the session's,
        // else the connection's (the hosted gateway's workspace and project
        // headers), else the configured one. With the session's alone, a
        // stateless hosted call, whose session state is its own, was refused
        // "workspace_id is required" by get_node and its siblings although
        // the connection named the workspace.
        let (default_workspace_id, default_project_id) =
            super::scope::read_scope_defaults(&self.client, Some(self.session.as_ref())).await;
        let workspace_id = explicit_workspace_id.or(default_workspace_id);
        let project_id = explicit_project_id.or_else(|| {
            if input
                .workspace_id
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
                && explicit_workspace_id != default_workspace_id
            {
                None
            } else {
                default_project_id
            }
        });

        // Preserve what the caller explicitly passed before applying account-mode defaults:
        // update actions only send is_personal when the caller set it, and their title lookups
        // must not filter by the new visibility value being applied.
        let explicit_is_personal = input.is_personal;
        // Lookups by reference and lists filter only on the is_personal the caller stated:
        // unstated, the API returns the team's items and the caller's own. Creates take the
        // account mode's default below.
        let lookup_is_personal = crate::domains::account_mode::lookup_is_personal(
            explicit_is_personal,
            state.team_context_degraded,
        );
        let update_lookup_is_personal =
            crate::domains::account_mode::lookup_is_personal(None, state.team_context_degraded);
        input.is_personal = crate::domains::account_mode::resolve_is_personal(
            state.active_execution_mode,
            explicit_is_personal,
            state.team_context_degraded,
        );

        match normalized_action.as_str() {
            // === Node Actions ===
            "search" => {
                let query = input
                    .query
                    .ok_or_else(|| Error::Validation("query is required for search".to_string()))?;
                let mut search_input = build_memory_search_input(
                    query,
                    input.workspace_id,
                    input.project_id,
                    workspace_id,
                    project_id,
                    input.node_type,
                    input.limit,
                );
                search_input.is_personal = explicit_is_personal;
                let tool = MemorySearchTool::new(self.client.clone());
                tool.execute(serde_json::to_value(&search_input).unwrap())
                    .await
            }
            "create_node" => {
                let node_type = input.node_type.ok_or_else(|| {
                    Error::Validation("node_type is required for create_node".to_string())
                })?;
                let title = input.title.ok_or_else(|| {
                    Error::Validation("title is required for create_node".to_string())
                })?;
                let node_type = normalize_node_type(&node_type)?;
                if title.trim().is_empty() {
                    return Err(Error::Validation("title is required".to_string()));
                }
                let params = CreateMemoryNodeParams {
                    node_type,
                    title,
                    content: input.content,
                    workspace_id: None,
                    project_id: None,
                    metadata: input.metadata,
                    is_personal: input.is_personal,
                };
                let (mut result, scope) = execute_write_with_scope_recovery(
                    &self.client,
                    &self.session,
                    raw_workspace_id.as_deref(),
                    raw_project_id.as_deref(),
                    params,
                    |params, workspace_id, project_id| {
                        params.workspace_id = workspace_id;
                        params.project_id = project_id;
                    },
                    |client, params| async move { client.create_memory_node(params).await },
                )
                .await?;
                ensure_write_answered(&result, "node")?;
                attach_scope_recovery_metadata(&mut result, &scope);
                let node_id = result
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "create_node",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Node saved successfully.",
                            "note": "Node creation is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!("Node created (ID: {}).\nProgress: completed.", node_id);
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "get_node" => {
                let node_id = input
                    .node_id
                    .ok_or_else(|| Error::Validation("node_id is required".to_string()))?;
                let node_lookup = node_id.trim().to_string();
                let node_listing = unless_whole_id(
                    &node_lookup,
                    nodes_for_reference(
                        &self.client,
                        workspace_id,
                        project_id,
                        input.node_type.clone(),
                        &node_lookup,
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &NODE,
                    LookupAction::READ,
                    "get_node",
                    None,
                    &node_lookup,
                    &node_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = match self.client.get_memory_node(id).await {
                    Ok(result) => result,
                    Err(error) if is_not_found_error(&error) => {
                        if let Some(elsewhere) = self.read_elsewhere(&NODE, id, workspace_id).await {
                            return Ok(elsewhere);
                        }
                        return Err(NODE.unknown_id_after_probe(id, error));
                    }
                    Err(error) => return Err(error),
                };
                let text = format_node_detail(&result);
                Ok(found.tool_result(text, result))
            }
            "update_node" => {
                let node_id = input
                    .node_id
                    .ok_or_else(|| Error::Validation("node_id is required".to_string()))?;
                let node_lookup = node_id.trim().to_string();
                let node_listing = unless_whole_id(
                    &node_lookup,
                    nodes_for_reference(
                        &self.client,
                        workspace_id,
                        project_id,
                        input.node_type.clone(),
                        &node_lookup,
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &NODE,
                    LookupAction::UPDATE,
                    "update_node",
                    None,
                    &node_lookup,
                    &node_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                // Accept `new_content` as the node body too: agents reach for
                // it by analogy with update_doc/supersede_node, and the API
                // used to silently drop everything (no-op "success") when the
                // expected fields were absent.
                let content = input.content.or(input.new_content);
                if input.title.is_none() && content.is_none() && input.metadata.is_none() {
                    return Err(Error::Validation(
                        "update_node requires at least one of: title, content (or new_content), metadata"
                            .to_string(),
                    ));
                }
                let params = UpdateMemoryNodeParams {
                    title: input.title,
                    content,
                    metadata: input.metadata,
                };
                let mut result = self
                    .client
                    .update_memory_node(id, params)
                    .await
                    .map_err(|error| NODE.unknown_id(id, error))?;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "update_node",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Node update completed.",
                            "note": "Node update is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!("Node updated: {}.\nProgress: completed.", id);
                Ok(found.tool_result(text, result))
            }
            "delete_node" => {
                let node_id = input
                    .node_id
                    .ok_or_else(|| Error::Validation("node_id is required".to_string()))?;
                let node_lookup = node_id.trim().to_string();
                let delete_all = input.delete_all.unwrap_or(false);
                let listing = nodes_for_reference(
                    &self.client,
                    workspace_id,
                    project_id,
                    input.node_type.clone(),
                    &node_lookup,
                );
                // A bulk delete counts the records it finds, by a whole id too.
                let node_listing = if delete_all {
                    listing.await?
                } else {
                    unless_whole_id(&node_lookup, listing).await?
                };
                if delete_all {
                    let matches = collect_bulk_delete_matches(
                        &node_listing,
                        &node_lookup,
                        NODE.title_fields,
                    );
                    if matches.is_empty() {
                        return Err(Error::Validation(format!(
                            "No exact node matches for \"{}\" to bulk-delete. Use list_nodes to inspect IDs.",
                            node_lookup
                        )));
                    }
                    let mut deleted = 0usize;
                    let mut errors = 0usize;
                    let mut lines = String::new();
                    for m in &matches {
                        match self.client.delete_memory_node(m.id).await {
                            Ok(_) => {
                                deleted += 1;
                                lines.push_str(&format!("- deleted \"{}\" ({})\n", m.title(), m.id));
                            }
                            Err(e) => {
                                errors += 1;
                                lines.push_str(&format!(
                                    "- FAILED \"{}\" ({}): {}\n",
                                    m.title(), m.id, e
                                ));
                            }
                        }
                    }
                    let text = format!(
                        "Bulk delete for \"{}\": {} node(s) deleted, {} error(s).\n{}",
                        node_lookup, deleted, errors, lines
                    );
                    return Ok(ToolResult::with_structured(
                        text,
                        serde_json::json!({
                            "deleted": deleted,
                            "errors": errors,
                            "matched": matches.len(),
                        }),
                    ));
                }
                let found = match resolve_from_collection_lookup(
                    &NODE,
                    LookupAction::DELETE,
                    "delete_node",
                    Some(DELETE_ALL_HINT),
                    &node_lookup,
                    &node_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = self
                    .client
                    .delete_memory_node(id)
                    .await
                    .map_err(|error| NODE.unknown_id(id, error))?;
                let text = "Node deleted successfully.";
                Ok(found.tool_result(text, result))
            }
            "list_nodes" => {
                if let Some(problem) = list_nodes_status_problem(input.status.as_deref()) {
                    return Err(Error::Validation(problem));
                }
                let row_filter = super::list_filters::rows(&input, explicit_is_personal)?;
                // P0 #5 — PreferencesHot warm cache, scoped to
                // node_type=preference or =constraint (the every-turn
                // [PREFERENCE] injection sources). Other node_types
                // (fact, lesson, habit, decision) bypass the cache —
                // they're either lower-frequency or covered by
                // dedicated caches (e.g. lessons via P0 #1).
                let node_type_normalised = input
                    .node_type
                    .as_ref()
                    .map(|s| s.trim().to_ascii_lowercase());
                let preferences_cache_eligible = matches!(
                    node_type_normalised.as_deref(),
                    Some("preference") | Some("constraint")
                ) && input.offset.unwrap_or(0) <= 0
                    // Its key names no filter.
                    && row_filter.is_empty();
                let user_scope_token = super::atlas_warm_cache::current_user_scope_token();
                let cached_nodes = if preferences_cache_eligible {
                    if let (Some(ws), Some(nt)) = (workspace_id, node_type_normalised.as_deref()) {
                        let cache_scope = mcp_types::atlas_layer::AtlasFederationScope {
                            workspace_id: ws,
                            project_id,
                            scope_hash:
                                super::atlas_warm_cache::scope_hash_for_preferences_hot(
                                    ws,
                                    user_scope_token.as_deref(),
                                    project_id,
                                    nt,
                                ),
                            user_scope: user_scope_token.clone(),
                        };
                        super::atlas_warm_cache::try_lookup(
                            &self.atlas_layer,
                            mcp_types::atlas_layer::AtlasWarmCacheKind::PreferencesHot,
                            cache_scope,
                            120, // primary baseline ms
                        )
                        .await
                    } else {
                        None
                    }
                } else {
                    None
                };
                let result = if let Some(bundle) = cached_nodes {
                    bundle.payload
                } else {
                    let r = mcp_client::with_list_offset(
                        input.offset,
                        self.client.list_memory_nodes_filtered(
                            workspace_id,
                            project_id,
                            input.node_type.clone(),
                            input.limit,
                            &row_filter,
                        ),
                    )
                    .await?;
                    if preferences_cache_eligible {
                        if let (Some(ws), Some(nt)) =
                            (workspace_id, node_type_normalised.as_deref())
                        {
                            let cache_scope = mcp_types::atlas_layer::AtlasFederationScope {
                                workspace_id: ws,
                                project_id,
                                scope_hash:
                                    super::atlas_warm_cache::scope_hash_for_preferences_hot(
                                        ws,
                                        user_scope_token.as_deref(),
                                        project_id,
                                        nt,
                                    ),
                                user_scope: user_scope_token.clone(),
                            };
                            super::atlas_warm_cache::put_in_background(
                                self.atlas_layer.clone(),
                                mcp_types::atlas_layer::AtlasWarmCacheKind::PreferencesHot,
                                cache_scope,
                                r.clone(),
                            );
                        }
                    }
                    r
                };
                let text = format_filtered_page("memory nodes", &result, input.offset, input.limit);
                Ok(ToolResult::with_structured(text, result))
            }
            "supersede_node" => {
                let node_id = input
                    .node_id
                    .ok_or_else(|| Error::Validation("node_id is required".to_string()))?;
                let new_content = input
                    .new_content
                    .ok_or_else(|| Error::Validation("new_content is required".to_string()))?;
                let node_lookup = node_id.trim().to_string();
                let id = match Uuid::parse_str(&node_lookup) {
                    Ok(id) => id,
                    Err(_) => {
                        let listing = nodes_for_reference(
                            &self.client,
                            workspace_id,
                            project_id,
                            input.node_type.clone(),
                            &node_lookup,
                        )
                        .await?;
                        match resolve_from_collection_lookup(
                            &NODE,
                            LookupAction::SUPERSEDE,
                            "supersede_node",
                            None,
                            &node_lookup,
                            &listing,
                        )? {
                            Lookup::Found(found) => found.id,
                            Lookup::Candidates(candidates) => return Ok(candidates),
                        }
                    }
                };
                let params = SupersedeMemoryNodeParams {
                    new_content,
                    reason: input.reason,
                    title: input.title,
                };
                let result = self
                    .client
                    .supersede_memory_node(id, params)
                    .await
                    .map_err(|error| NODE.unknown_id(id, error))?;
                let new_id = result
                    .get("new_node_id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let text = format!("Node superseded: {id} → {new_id}.");
                Ok(ToolResult::with_structured(text, result))
            }
            "create_decision" => {
                let title = input
                    .title
                    .ok_or_else(|| Error::Validation("title is required".to_string()))?;
                let decision_input = CreateDecisionInput {
                    workspace_id: input.workspace_id,
                    project_id: input.project_id,
                    title,
                    content: input.content,
                    rationale: input.rationale,
                    alternatives: input.alternatives,
                    scope: input.scope,
                    confidence: input.confidence,
                    supersedes: input.supersedes,
                    category: input.category,
                    tags: input.tags,
                    session_id: input.session_id,
                    is_personal: input.is_personal,
                };
                execute_create_decision(&self.client, self.session.as_ref(), decision_input).await
            }
            "decision_action" => {
                let decision_id = input
                    .decision_id
                    .or(input.node_id)
                    .ok_or_else(|| Error::Validation("decision_id is required".to_string()))?;
                let decision_action = input.decision_action.ok_or_else(|| {
                    Error::Validation(format!(
                        "decision_action is required (one of: {})",
                        mcp_client::DECISION_ACTIONS.join(", ")
                    ))
                })?;
                let action_input = DecisionActionInput {
                    workspace_id: input.workspace_id,
                    project_id: input.project_id,
                    decision_id,
                    decision_action,
                    successor_id: input.successor_id,
                    // `rationale` reads as the reason too; it used to be
                    // dropped silently, leaving the default reason (#404).
                    reason: input.reason.or(input.rationale),
                    title: input.title,
                    url: input.url,
                };
                execute_decision_action(&self.client, self.session.as_ref(), action_input).await
            }
            "decisions" => {
                let decisions_input = MemoryDecisionsInput {
                    workspace_id: input.workspace_id,
                    project_id: input.project_id,
                    query: input.query,
                    category: input.category,
                    limit: input.limit,
                    sort: input.sort,
                    status: input.status,
                    since: input.since,
                    offset: input.offset,
                    source: input.source,
                };
                let tool =
                    MemoryDecisionsTool::with_session_and_atlas(
                        self.client.clone(),
                        self.session.clone(),
                        self.atlas_layer.clone(),
                    );
                let res = tool
                    .execute(serde_json::to_value(&decisions_input).unwrap())
                    .await;
                match res {
                    Ok(r) => {
                        consume_grounding_memory_tool(&self.session).await;
                        Ok(r)
                    }
                    Err(err) if super::workspace_drift::is_workspace_access_error(&err) => {
                        Ok(super::workspace_drift::drift_collection_result(
                            "decisions",
                            workspace_id,
                            None,
                        ))
                    }
                    Err(err) => Err(err),
                }
            }

            // === Event Actions ===
            "create_event" => {
                let event_type = input
                    .event_type
                    .ok_or_else(|| Error::Validation("event_type is required".to_string()))?;
                if is_reserved_plan_event_type(&event_type) {
                    return Err(reserved_plan_event_error());
                }
                let title = input
                    .title
                    .filter(|title| !title.trim().is_empty())
                    .ok_or_else(|| Error::Validation("title is required".to_string()))?;
                let title_for_user = title.clone();
                // The API stores some types under another (bug and feature as
                // ticket, conversation as chat) and records nothing of the
                // type asked for; record it, so list_events and get_event can
                // tell them apart (#410).
                let metadata = match input.metadata {
                    Some(Value::Object(mut fields)) => {
                        fields
                            .entry("original_type".to_string())
                            .or_insert_with(|| Value::String(event_type.trim().to_ascii_lowercase()));
                        Some(Value::Object(fields))
                    }
                    None => Some(serde_json::json!({
                        "original_type": event_type.trim().to_ascii_lowercase()
                    })),
                    other => other,
                };
                let params = mcp_client::CreateMemoryEventParams {
                    event_type,
                    title,
                    content: input.content,
                    workspace_id: None,
                    project_id: None,
                    metadata,
                    is_personal: input.is_personal,
                };
                let (created, scope) = execute_write_with_scope_recovery(
                    &self.client,
                    &self.session,
                    raw_workspace_id.as_deref(),
                    raw_project_id.as_deref(),
                    params,
                    |params, workspace_id, project_id| {
                        params.workspace_id = workspace_id;
                        params.project_id = project_id;
                    },
                    |client, params| async move { client.create_memory_event(params).await },
                )
                .await?;
                let event_id = created.id.to_string();
                let mut result = serde_json::to_value(&created)
                    .unwrap_or_else(|_| serde_json::json!({ "id": event_id.clone() }));
                attach_scope_recovery_metadata(&mut result, &scope);
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "create_event",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Event saved successfully.",
                            "note": "Event creation is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!(
                    "Event created: {} (ID: {}).\nProgress: completed.",
                    one_line(&title_for_user), event_id
                );
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "get_event" => {
                let event_id = input
                    .event_id
                    .as_ref()
                    .ok_or_else(|| Error::Validation("event_id is required".to_string()))?;
                let read_scope = self.resolve_scope_for_input(&input).await?;
                let workspace_id = read_scope.workspace_id;
                let project_id = read_scope.project_id;
                let event_lookup = event_id.trim().to_string();
                let events_listing = unless_whole_id(
                    &event_lookup,
                    events_for_reference(
                        &self.client,
                        workspace_id,
                        project_id,
                        input.event_type.clone(),
                        &event_lookup,
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &EVENT,
                    LookupAction::READ,
                    "get_event",
                    None,
                    &event_lookup,
                    &events_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                match self.client.get_memory_event(id).await {
                    Ok(result) => {
                        consume_grounding_memory_tool(&self.session).await;
                        let text = format_event_detail(&result);
                        Ok(found.tool_result(text, result))
                    }
                    Err(err) if is_not_found_error(&err) => {
                        if let Some(elsewhere) = self.read_elsewhere(&EVENT, id, workspace_id).await {
                            return Ok(elsewhere);
                        }
                        consume_grounding_memory_tool(&self.session).await;
                        Ok(ToolResult::with_structured(
                            format!(
                                "Memory event {} was not found. The ID may be stale or may refer to another recall result type; use session(action=\"recall\", query=\"...\") or memory(action=\"list_events\") to locate the current item.",
                                event_id
                            ),
                            serde_json::json!({
                                "found": false,
                                "event_id": event_id,
                                "reason": "not_found",
                                "suggested_actions": [
                                    "session(action=\"recall\", query=\"<keywords>\")",
                                    "memory(action=\"list_events\")"
                                ]
                            }),
                        ))
                    }
                    Err(err) => Err(err),
                }
            }
            "update_event" => {
                let event_id = input
                    .event_id
                    .as_ref()
                    .ok_or_else(|| Error::Validation("event_id is required".to_string()))?;
                let read_scope = self.resolve_scope_for_input(&input).await?;
                let workspace_id = read_scope.workspace_id;
                let project_id = read_scope.project_id;
                let event_lookup = event_id.trim().to_string();
                let events_listing = unless_whole_id(
                    &event_lookup,
                    events_for_reference(
                        &self.client,
                        workspace_id,
                        project_id,
                        input.event_type.clone(),
                        &event_lookup,
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &EVENT,
                    LookupAction::UPDATE,
                    "update_event",
                    None,
                    &event_lookup,
                    &events_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let params = UpdateMemoryEventParams {
                    title: input.title,
                    content: input.content,
                    metadata: input.metadata,
                };
                let mut result = self
                    .client
                    .update_memory_event(id, params)
                    .await
                    .map_err(|error| EVENT.unknown_id(id, error))?;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "update_event",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Event update completed.",
                            "note": "Event update is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!("Event updated: {}.\nProgress: completed.", id);
                Ok(found.tool_result(text, result))
            }
            "delete_event" => {
                let event_id = input
                    .event_id
                    .as_ref()
                    .ok_or_else(|| Error::Validation("event_id is required".to_string()))?;
                let read_scope = self.resolve_scope_for_input(&input).await?;
                let workspace_id = read_scope.workspace_id;
                let project_id = read_scope.project_id;
                let event_lookup = event_id.trim().to_string();
                let delete_all = input.delete_all.unwrap_or(false);
                let listing = events_for_reference(
                    &self.client,
                    workspace_id,
                    project_id,
                    input.event_type.clone(),
                    &event_lookup,
                );
                // A bulk delete counts the records it finds, by a whole id too.
                let events_listing = if delete_all {
                    listing.await?
                } else {
                    unless_whole_id(&event_lookup, listing).await?
                };
                if delete_all {
                    let matches = collect_bulk_delete_matches(
                        &events_listing,
                        &event_lookup,
                        EVENT.title_fields,
                    );
                    if matches.is_empty() {
                        return Err(Error::Validation(format!(
                            "No exact event matches for \"{}\" to bulk-delete. Use list_events to inspect IDs.",
                            event_lookup
                        )));
                    }
                    let mut deleted = 0usize;
                    let mut errors = 0usize;
                    let mut lines = String::new();
                    for m in &matches {
                        match self.client.delete_memory_event(m.id).await {
                            Ok(_) => {
                                deleted += 1;
                                lines.push_str(&format!("- deleted \"{}\" ({})\n", m.title(), m.id));
                            }
                            Err(e) => {
                                errors += 1;
                                lines.push_str(&format!(
                                    "- FAILED \"{}\" ({}): {}\n",
                                    m.title(), m.id, e
                                ));
                            }
                        }
                    }
                    let text = format!(
                        "Bulk delete for \"{}\": {} event(s) deleted, {} error(s).\n{}",
                        event_lookup, deleted, errors, lines
                    );
                    return Ok(ToolResult::with_structured(
                        text,
                        serde_json::json!({
                            "deleted": deleted,
                            "errors": errors,
                            "matched": matches.len(),
                        }),
                    ));
                }
                let found = match resolve_from_collection_lookup(
                    &EVENT,
                    LookupAction::DELETE,
                    "delete_event",
                    Some(DELETE_ALL_HINT),
                    &event_lookup,
                    &events_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = self
                    .client
                    .delete_memory_event(id)
                    .await
                    .map_err(|error| EVENT.unknown_id(id, error))?;
                let text = "Event deleted successfully.";
                Ok(found.tool_result(text, result))
            }
            "distill_event" => {
                let event_id = input
                    .event_id
                    .ok_or_else(|| Error::Validation("event_id is required".to_string()))?;
                let id = Uuid::parse_str(&event_id)
                    .map_err(|_| Error::Validation("Invalid event_id UUID".to_string()))?;
                let result = self.client.distill_memory_event(id).await?;
                Ok(ToolResult::with_structured(
                    "Event distilled successfully.".to_string(),
                    result,
                ))
            }
            "list_events" => {
                let read_scope = self.resolve_scope_for_input(&input).await?;
                let workspace_id = read_scope.workspace_id;
                let project_id = read_scope.project_id;
                // A8b: try the regional warm cache first (~30ms p95
                // when populated by another pod in this region).
                // Lookup respects a 50ms hard cap; on miss/error we
                // fall through to the primary call unchanged.
                //
                // The API answers a listing with what its caller may
                // read: their own personal events and the events of the
                // projects open to them, of the type and number asked
                // for. So a page is kept for its request (type and limit
                // are in the key) and for its reader only: the warm cache
                // keys it by `user_scope`, and keeps nothing for a caller
                // without one. Kept under the workspace's key alone, it
                // was every member's answer for 30 s. A later page
                // neither reads nor writes it (#411).
                // Nor does a filtered one: the key names no filter.
                let row_filter = super::list_filters::rows(&input, explicit_is_personal)?;
                let first_page = input.offset.unwrap_or(0) <= 0 && row_filter.is_empty();
                let warm_scope = workspace_id.filter(|_| first_page).map(|ws| {
                    mcp_types::atlas_layer::AtlasFederationScope {
                        workspace_id: ws,
                        project_id,
                        scope_hash: super::atlas_warm_cache::scope_hash_for_memory_events_page(
                            ws,
                            project_id,
                            input.event_type.as_deref(),
                            input.limit,
                        ),
                        user_scope: super::atlas_warm_cache::current_user_scope_token(),
                    }
                });
                let mut served_from_cache = false;
                let mut cache_age_ms: Option<u64> = None;
                let cached_result = match warm_scope.clone() {
                    Some(scope) => {
                        super::atlas_warm_cache::try_lookup_accelerated(
                            &self.client,
                            &self.acceleration_layer,
                            &self.atlas_layer,
                            mcp_types::atlas_layer::AtlasWarmCacheKind::MemoryEventsHot,
                            scope,
                            130, // primary baseline ms — list_events 134ms p95
                        )
                        .await
                    }
                    None => None,
                };

                let raw_result = if let Some(bundle) = cached_result {
                    served_from_cache = true;
                    cache_age_ms = bundle.age_ms;
                    // This reader's own answer to this same request: its
                    // type and limit were applied when it was kept (#410).
                    bundle.payload
                } else {
                    let event_type = input
                        .event_type
                        .as_deref()
                        .map(str::trim)
                        .filter(|event_type| !event_type.is_empty());
                    let listed = match event_type {
                        // A type's rows are counted as they are shown: the
                        // API counts those of the type they are stored under.
                        Some(event_type) => {
                            self.client
                                .list_typed_memory_events(
                                    workspace_id,
                                    project_id,
                                    event_type,
                                    input.limit,
                                    input.offset,
                                    &row_filter,
                                )
                                .await
                        }
                        None => {
                            mcp_client::with_list_offset(
                                input.offset,
                                self.client.list_memory_events_filtered(
                                    workspace_id,
                                    project_id,
                                    None,
                                    input.limit,
                                    &row_filter,
                                ),
                            )
                            .await
                        }
                    };
                    let primary = match listed {
                        Ok(p) => p,
                        Err(err)
                            if super::workspace_drift::is_workspace_access_error(&err) =>
                        {
                            return Ok(super::workspace_drift::drift_collection_result(
                                "events",
                                workspace_id,
                                None,
                            ));
                        }
                        Err(err) => return Err(err),
                    };
                    // Best-effort write-back so the next pod in this
                    // region serves this reader's same request from cache.
                    if let Some(scope) = warm_scope {
                        super::atlas_warm_cache::put_accelerated_in_background(
                            self.acceleration_layer.clone(),
                            self.atlas_layer.clone(),
                            mcp_types::atlas_layer::AtlasWarmCacheKind::MemoryEventsHot,
                            scope,
                            primary.clone(),
                        );
                    }
                    primary
                };

                // Stamp provenance markers on the structured envelope
                // (cache hit / served_from / age) without changing
                // the response shape clients already consume.
                let mut result = raw_result;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "served_from".to_string(),
                        serde_json::Value::String(if served_from_cache {
                            "regional_warm_cache".to_string()
                        } else {
                            "primary_server".to_string()
                        }),
                    );
                    obj.insert(
                        "cache_hit".to_string(),
                        serde_json::Value::Bool(served_from_cache),
                    );
                    if let Some(age) = cache_age_ms {
                        obj.insert(
                            "cache_age_ms".to_string(),
                            serde_json::Value::Number(age.into()),
                        );
                    }
                }
                let mut text = format_collection_page("events", &result, input.offset, input.limit);
                if let Some(read) = result.get("looked_through").and_then(Value::as_u64) {
                    text = format!(
                        "{}\nOnly the newest {} events stored as this type were looked through. memory(action=\"search\", query=\"...\") finds older ones.",
                        text.trim_end(),
                        group_digits(read as usize)
                    );
                }
                if served_from_cache {
                    text = format!("[WARM_CACHE] {text} (age {}ms)\n", cache_age_ms.unwrap_or(0));
                }
                Ok(ToolResult::with_structured(text, result))
            }
            "import_batch" => {
                let events = input
                    .events
                    .ok_or_else(|| Error::Validation("events array is required".to_string()))?;
                let event_count = events.len();
                // The batch's visibility (the caller's, else the account
                // mode's default, as for create_event) is stated on each
                // event that states none.
                let params = ImportMemoryEventsParams {
                    events,
                    workspace_id: None,
                    project_id: None,
                    is_personal: input.is_personal,
                };
                let (mut result, scope) = execute_write_with_scope_recovery(
                    &self.client,
                    &self.session,
                    raw_workspace_id.as_deref(),
                    raw_project_id.as_deref(),
                    params,
                    |params, workspace_id, project_id| {
                        params.workspace_id = workspace_id;
                        params.project_id = project_id;
                    },
                    |client, params| async move { client.import_memory_events(params).await },
                )
                .await?;
                let text = imported_events_text(&result, event_count);
                attach_scope_recovery_metadata(&mut result, &scope);
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "import_batch",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Event import completed.",
                            "note": "Import is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }

            // === Task Actions ===
            "create_task" => {
                let title = input
                    .title
                    .ok_or_else(|| Error::Validation("title is required".to_string()))?;
                require_explicit_task_workspace(raw_workspace_id.as_deref())?;
                let plan_id = input_plan_id;
                let title_for_user = title.clone();
                let params = CreateTaskParams {
                    title,
                    description: input.description,
                    content: input.content,
                    priority: input.priority,
                    status: input.task_status,
                    plan_id,
                    plan_step_id: input.plan_step_id,
                    tags: input.tags,
                    order: input.order,
                    due_at: input.due_at,
                    is_personal: input.is_personal,
                    workspace_id: None,
                    project_id: None,
                };
                let (mut result, scope) = execute_write_with_scope_recovery(
                    &self.client,
                    &self.session,
                    raw_workspace_id.as_deref(),
                    raw_project_id.as_deref(),
                    params,
                    |params, workspace_id, project_id| {
                        params.workspace_id = workspace_id;
                        params.project_id = project_id;
                    },
                    |client, params| async move { client.create_task(params).await },
                )
                .await?;
                ensure_write_answered(&result, "task")?;
                attach_scope_recovery_metadata(&mut result, &scope);
                let task_id = result
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "create_task",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Task saved successfully.",
                            "note": "Task creation is synchronous and complete when this response is returned."
                        }),
                    );
                }
                // The create endpoint takes no blocked reason and dropped it;
                // set it right after, as update_task does (#413).
                let mut reason_line = String::new();
                if let Some(reason) = input
                    .blocked_reason
                    .clone()
                    .filter(|reason| !reason.trim().is_empty())
                {
                    if let Ok(id) = Uuid::parse_str(&task_id) {
                        let update = mcp_client::UpdateTaskParams {
                            blocked_reason: Some(reason.clone()),
                            ..Default::default()
                        };
                        match self.client.update_task(id, update).await {
                            Ok(_) => {
                                reason_line = format!("\nBlocked: {}", one_line(&reason));
                                if let Some(obj) = result.as_object_mut() {
                                    obj.insert("blocked_reason".to_string(), serde_json::json!(reason));
                                }
                            }
                            Err(error) => {
                                reason_line = format!(
                                    "\nThe blocked reason was not saved ({error}); set it with update_task."
                                );
                            }
                        }
                    }
                }
                let text = format!(
                    "Task created: {} (ID: {}).{}\nProgress: completed.",
                    one_line(&title_for_user), task_id, reason_line
                );
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "get_task" => {
                let task_id = input
                    .task_id
                    .ok_or_else(|| Error::Validation("task_id is required".to_string()))?;
                require_explicit_task_workspace(raw_workspace_id.as_deref())?;
                let task_lookup = task_id.trim().to_string();
                let plan_id = input_plan_id;
                let task_listing = unless_whole_id(
                    &task_lookup,
                    self.client.list_tasks(
                        workspace_id,
                        project_id,
                        plan_id,
                        None,
                        Some(100),
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &TASK,
                    LookupAction::READ,
                    "get_task",
                    None,
                    &task_lookup,
                    &task_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = match self.client.get_task(id).await {
                    Ok(result) => result,
                    Err(error) if is_not_found_error(&error) => {
                        if let Some(elsewhere) = self.read_elsewhere(&TASK, id, workspace_id).await {
                            return Ok(elsewhere);
                        }
                        return Err(TASK.unknown_id_after_probe(id, error));
                    }
                    Err(error) => return Err(error),
                };
                consume_grounding_memory_tool(&self.session).await;
                let text = format_task_detail(&result);
                Ok(found.tool_result(text, result))
            }
            "update_task" => {
                let task_id = input
                    .task_id
                    .ok_or_else(|| Error::Validation("task_id is required".to_string()))?;
                require_explicit_task_workspace(raw_workspace_id.as_deref())?;
                let task_lookup = task_id.trim().to_string();
                let plan_id = input_plan_id;
                let task_listing = unless_whole_id(
                    &task_lookup,
                    self.client.list_tasks(
                        workspace_id,
                        project_id,
                        plan_id,
                        None,
                        Some(100),
                    ),
                )
                .await?;
                let (action, hint) =
                    lookup::update_action(input.task_status.as_deref(), OPEN_TASK_STATUSES);
                let found = match resolve_from_collection_lookup(
                    &TASK,
                    action,
                    "update_task",
                    hint,
                    &task_lookup,
                    &task_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let params = UpdateTaskParams {
                    title: input.title,
                    description: input.description,
                    content: input.content,
                    status: input.task_status,
                    priority: input.priority,
                    plan_id,
                    order: input.order,
                    code_refs: input.code_refs,
                    tags: input.tags,
                    blocked_reason: input.blocked_reason,
                    due_at: input.due_at,
                    clear_due_at: input.clear_due_at,
                };

                if let Some(target_status) = status_only_task_update(&params) {
                    let mut current = self
                        .client
                        .get_task(id)
                        .await
                        .map_err(|error| TASK.unknown_id(id, error))?;
                    if task_status_from_result(&current)
                        .is_some_and(|current_status| current_status.eq_ignore_ascii_case(target_status))
                    {
                        if let Some(obj) = current.as_object_mut() {
                            obj.insert(
                                "operation_status".to_string(),
                                serde_json::json!({
                                    "operation": "update_task",
                                    "state": "completed",
                                    "changed": false,
                                    "reason": "already_in_target_status",
                                    "status": target_status,
                                }),
                            );
                            obj.insert(
                                "user_visibility_hint".to_string(),
                                serde_json::json!({
                                    "announce_now": format!("Task is already {target_status}. No changes were needed."),
                                    "note": "A repeated status-only update is a successful no-op."
                                }),
                            );
                        }
                        let text = format!(
                            "Task already has status '{}'; no changes were needed.\nProgress: completed.",
                            target_status
                        );
                        return Ok(found.tool_result(text, current));
                    }
                }
                let mut result = self
                    .client
                    .update_task(id, params)
                    .await
                    .map_err(|error| TASK.unknown_id(id, error))?;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "update_task",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Task update completed.",
                            "note": "Task update is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!("Task updated: {}.\nProgress: completed.", id);
                Ok(found.tool_result(text, result))
            }
            "delete_task" => {
                let task_id = input
                    .task_id
                    .ok_or_else(|| Error::Validation("task_id is required".to_string()))?;
                require_explicit_task_workspace(raw_workspace_id.as_deref())?;
                let task_lookup = task_id.trim().to_string();
                let plan_id = input_plan_id;
                let task_listing = unless_whole_id(
                    &task_lookup,
                    self.client.list_tasks(
                        workspace_id,
                        project_id,
                        plan_id,
                        input.task_status.clone(),
                        Some(100),
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &TASK,
                    LookupAction::DELETE,
                    "delete_task",
                    None,
                    &task_lookup,
                    &task_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = self
                    .client
                    .delete_task(id)
                    .await
                    .map_err(|error| TASK.unknown_id(id, error))?;
                let text = "Task deleted successfully.";
                Ok(found.tool_result(text, result))
            }
            "list_tasks" => {
                require_explicit_task_workspace(raw_workspace_id.as_deref())?;
                // Use the same normalized filters for the request and its warm cache key.
                let plan_id = input_plan_id;
                let task_status_clone = input.task_status.clone();
                let limit_clone = input.limit;
                let offset_clone = input.offset;
                let task_filters = mcp_client::TaskListFilters {
                    query: input.query.as_deref().map(str::trim)
                        .filter(|q| !q.is_empty()).map(str::to_owned),
                    priority: input.priority.clone(),
                    is_personal: explicit_is_personal,
                    created_after: input.created_after.clone(),
                    created_before: input.created_before.clone(),
                    completed_after: input.completed_after.clone(),
                    completed_before: input.completed_before.clone(),
                    due_after: input.due_after.clone(),
                    due_before: input.due_before.clone(),
                };
                let filter_str = serde_json::to_string(&(
                    plan_id,
                    &task_status_clone,
                    limit_clone,
                    offset_clone,
                    &task_filters,
                )).map_err(Error::Serialization)?;
                let user_scope_token =
                    super::atlas_warm_cache::current_user_scope_token();
                let scope_hash = if let Some(ws) = workspace_id {
                    super::atlas_warm_cache::scope_hash_for_list(
                        ws,
                        user_scope_token.as_deref(),
                        project_id,
                        "tasks",
                        Some(&filter_str),
                    )
                } else {
                    String::new()
                };
                let client = self.client.clone();
                let user_scope_for_fetch = user_scope_token.clone();
                // An answer that may be a part of the tasks is not kept.
                let cached_workspace =
                    workspace_id.filter(|_| !task_filters.picked_by_the_client());
                let fetch_result = super::atlas_warm_cache::fetch_or_cache(
                    &self.atlas_layer,
                    mcp_types::atlas_layer::AtlasWarmCacheKind::MemoryTasksHot,
                    cached_workspace,
                    user_scope_for_fetch.as_deref(),
                    project_id,
                    scope_hash,
                    150,
                    || async move {
                        mcp_client::with_list_offset(
                            offset_clone,
                            client.list_tasks_filtered(
                                workspace_id,
                                project_id,
                                plan_id,
                                task_status_clone,
                                limit_clone,
                                &task_filters,
                            ),
                        )
                        .await
                    },
                )
                .await;
                let result = match fetch_result {
                    Ok(r) => r,
                    Err(err) if super::workspace_drift::is_workspace_access_error(&err) => {
                        return Ok(super::workspace_drift::drift_collection_result(
                            "tasks",
                            workspace_id,
                            None,
                        ));
                    }
                    Err(err) => return Err(err),
                };
                let text = format_filtered_page("tasks", &result, input.offset, input.limit);
                Ok(ToolResult::with_structured(text, result))
            }
            "reorder_tasks" => {
                let task_ids = input
                    .task_ids
                    .ok_or_else(|| Error::Validation("task_ids array is required".to_string()))?;
                let uuids = task_ids
                    .iter()
                    .map(|raw| {
                        Uuid::parse_str(raw.trim()).map_err(|_| {
                            Error::Validation(format!(
                                "task_ids holds \"{}\", which is not a task's UUID. Nothing was reordered; memory(action=\"list_tasks\") lists tasks with their ids.",
                                one_line(raw)
                            ))
                        })
                    })
                    .collect::<Result<Vec<Uuid>>>()?;
                if uuids.is_empty() {
                    return Err(Error::Validation("No valid UUIDs in task_ids".to_string()));
                }
                require_explicit_task_workspace(raw_workspace_id.as_deref())?;
                let plan_id = input_plan_id.ok_or_else(|| {
                    Error::Validation(
                        "plan_id is required for reorder_tasks: the plan whose tasks these are. Tasks outside a plan have no order to set.".to_string(),
                    )
                })?;
                let result = self.client.reorder_tasks(uuids, plan_id).await?;
                Ok(ToolResult::with_structured(
                    "Tasks reordered successfully.".to_string(),
                    result,
                ))
            }

            // === Todo Actions ===
            "create_todo" => {
                let title = input
                    .title
                    .filter(|title| !title.trim().is_empty())
                    .ok_or_else(|| Error::Validation("title is required".to_string()))?;
                let title_for_user = title.clone();
                let params = CreateTodoParams {
                    title,
                    content: input.content,
                    priority: input.todo_priority,
                    due_at: input.due_at,
                    is_personal: input.is_personal,
                    workspace_id: None,
                    project_id: None,
                };
                let (mut result, scope) = execute_write_with_scope_recovery(
                    &self.client,
                    &self.session,
                    raw_workspace_id.as_deref(),
                    raw_project_id.as_deref(),
                    params,
                    |params, workspace_id, project_id| {
                        params.workspace_id = workspace_id;
                        params.project_id = project_id;
                    },
                    |client, params| async move { client.create_todo(params).await },
                )
                .await?;
                ensure_write_answered(&result, "todo")?;
                attach_scope_recovery_metadata(&mut result, &scope);
                let todo_id = result
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "create_todo",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Todo saved successfully.",
                            "note": "Todo creation is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!(
                    "Todo created: {} (ID: {}).\nProgress: completed.",
                    one_line(&title_for_user), todo_id
                );
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "get_todo" => {
                let todo_id = input
                    .todo_id
                    .ok_or_else(|| Error::Validation("todo_id is required".to_string()))?;
                let todo_lookup = todo_id.trim().to_string();
                let todo_listing = unless_whole_id(
                    &todo_lookup,
                    self.client.list_todos(ListTodosParams {
                        workspace_id,
                        project_id,
                        status: input.todo_status.clone(),
                        priority: input.todo_priority.clone(),
                        is_personal: lookup_is_personal,
                        scope: input.scope.clone(),
                        query: Some(todo_lookup.clone()),
                        created_after: None,
                        created_before: None,
                        updated_after: None,
                        updated_before: None,
                        due_after: None,
                        due_before: None,
                        completed_after: None,
                        completed_before: None,
                        limit: Some(100),
                        page: None,
                    }),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &TODO,
                    LookupAction::READ,
                    "get_todo",
                    None,
                    &todo_lookup,
                    &todo_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = match self.client.get_todo(id).await {
                    Ok(result) => result,
                    Err(error) if is_not_found_error(&error) => {
                        if let Some(elsewhere) = self.read_elsewhere(&TODO, id, workspace_id).await {
                            return Ok(elsewhere);
                        }
                        return Err(TODO.unknown_id_after_probe(id, error));
                    }
                    Err(error) => return Err(error),
                };
                consume_grounding_memory_tool(&self.session).await;
                let text = format_todo_detail(&result);
                Ok(found.tool_result(text, result))
            }
            "update_todo" => {
                let todo_id = input
                    .todo_id
                    .ok_or_else(|| Error::Validation("todo_id is required".to_string()))?;
                let todo_lookup = todo_id.trim().to_string();
                let todo_listing = unless_whole_id(
                    &todo_lookup,
                    self.client.list_todos(ListTodosParams {
                        workspace_id,
                        project_id,
                        // `todo_status`, `todo_priority`, and `is_personal` are
                        // the new values here, not filters: the todo being
                        // changed does not have them yet.
                        status: None,
                        priority: None,
                        is_personal: update_lookup_is_personal,
                        scope: input.scope.clone(),
                        query: Some(todo_lookup.clone()),
                        created_after: None,
                        created_before: None,
                        updated_after: None,
                        updated_before: None,
                        due_after: None,
                        due_before: None,
                        completed_after: None,
                        completed_before: None,
                        limit: Some(100),
                        page: None,
                    }),
                )
                .await?;
                let (action, hint) =
                    lookup::update_action(input.todo_status.as_deref(), OPEN_TODO_STATUSES);
                let found = match resolve_from_collection_lookup(
                    &TODO,
                    action,
                    "update_todo",
                    hint,
                    &todo_lookup,
                    &todo_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let params = UpdateTodoParams {
                    title: input.title,
                    content: input.content,
                    priority: input.todo_priority,
                    due_at: input.due_at,
                    clear_due_at: input.clear_due_at,
                    status: input.todo_status,
                    is_personal: explicit_is_personal,
                };
                let mut result = self
                    .client
                    .update_todo(id, params)
                    .await
                    .map_err(|error| TODO.unknown_id(id, error))?;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "update_todo",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Todo update completed.",
                            "note": "Todo update is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!("Todo updated: {}.\nProgress: completed.", id);
                Ok(found.tool_result(text, result))
            }
            "delete_todo" => {
                let todo_id = input
                    .todo_id
                    .ok_or_else(|| Error::Validation("todo_id is required".to_string()))?;
                let todo_lookup = todo_id.trim().to_string();
                let todo_listing = unless_whole_id(
                    &todo_lookup,
                    self.client.list_todos(ListTodosParams {
                        workspace_id,
                        project_id,
                        status: input.todo_status.clone(),
                        priority: input.todo_priority.clone(),
                        is_personal: lookup_is_personal,
                        scope: input.scope.clone(),
                        query: Some(todo_lookup.clone()),
                        created_after: None,
                        created_before: None,
                        updated_after: None,
                        updated_before: None,
                        due_after: None,
                        due_before: None,
                        completed_after: None,
                        completed_before: None,
                        limit: Some(100),
                        page: None,
                    }),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &TODO,
                    LookupAction::DELETE,
                    "delete_todo",
                    None,
                    &todo_lookup,
                    &todo_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = self
                    .client
                    .delete_todo(id)
                    .await
                    .map_err(|error| TODO.unknown_id(id, error))?;
                let text = "Todo deleted successfully.";
                Ok(found.tool_result(text, result))
            }
            "complete_todo" => {
                let todo_id = input
                    .todo_id
                    .ok_or_else(|| Error::Validation("todo_id is required".to_string()))?;
                let todo_lookup = todo_id.trim().to_string();
                let todo_listing = unless_whole_id(
                    &todo_lookup,
                    self.client.list_todos(ListTodosParams {
                        workspace_id,
                        project_id,
                        status: input.todo_status.clone(),
                        priority: input.todo_priority.clone(),
                        is_personal: lookup_is_personal,
                        scope: input.scope.clone(),
                        query: Some(todo_lookup.clone()),
                        created_after: None,
                        created_before: None,
                        updated_after: None,
                        updated_before: None,
                        due_after: None,
                        due_before: None,
                        completed_after: None,
                        completed_before: None,
                        limit: Some(100),
                        page: None,
                    }),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &TODO,
                    LookupAction::COMPLETE,
                    "complete_todo",
                    None,
                    &todo_lookup,
                    &todo_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = self
                    .client
                    .complete_todo(id)
                    .await
                    .map_err(|error| TODO.unknown_id(id, error))?;
                let text = "Todo completed successfully.";
                Ok(found.tool_result(text, result))
            }
            "list_todos" => {
                // P1 #6 — MemoryTodosHot warm cache. 30 s TTL.
                // The key holds every parameter: without the dates, one
                // span of time was answered with another's todos.
                let params = ListTodosParams {
                    workspace_id,
                    project_id,
                    status: input.todo_status,
                    priority: input.todo_priority,
                    is_personal: lookup_is_personal,
                    scope: input.scope,
                    query: input.query,
                    created_after: input.created_after,
                    created_before: input.created_before,
                    updated_after: input.updated_after,
                    updated_before: input.updated_before,
                    due_after: input.due_after,
                    due_before: input.due_before,
                    completed_after: input.completed_after,
                    completed_before: input.completed_before,
                    // A later page by number: the todos API pages that way (#411).
                    limit: input
                        .limit
                        .or_else(|| input.offset.filter(|offset| *offset > 0).map(|_| 20)),
                    page: input
                        .offset
                        .filter(|offset| *offset > 0)
                        .map(|offset| offset / input.limit.unwrap_or(20).clamp(1, 100) + 1),
                };
                let filter_str = serde_json::to_string(&params).map_err(Error::Serialization)?;
                let user_scope_token =
                    super::atlas_warm_cache::current_user_scope_token();
                let scope_hash = if let Some(ws) = workspace_id {
                    super::atlas_warm_cache::scope_hash_for_list(
                        ws,
                        user_scope_token.as_deref(),
                        project_id,
                        "todos",
                        Some(&filter_str),
                    )
                } else {
                    String::new()
                };
                let client = self.client.clone();
                let user_scope_for_fetch = user_scope_token.clone();
                let fetch_result = super::atlas_warm_cache::fetch_or_cache(
                    &self.atlas_layer,
                    mcp_types::atlas_layer::AtlasWarmCacheKind::MemoryTodosHot,
                    workspace_id,
                    user_scope_for_fetch.as_deref(),
                    project_id,
                    scope_hash,
                    150,
                    || async move { client.list_todos(params).await },
                )
                .await;
                let result = match fetch_result {
                    Ok(r) => r,
                    Err(err) if super::workspace_drift::is_workspace_access_error(&err) => {
                        return Ok(super::workspace_drift::drift_collection_result(
                            "todos",
                            workspace_id,
                            None,
                        ));
                    }
                    Err(err) => return Err(err),
                };
                let text = format_collection_page("todos", &result, input.offset, input.limit);
                Ok(ToolResult::with_structured(text, result))
            }

            // === Diagram Actions ===
            "create_diagram" => {
                let title = input
                    .title
                    .ok_or_else(|| Error::Validation("title is required".to_string()))?;
                let content = input.content.ok_or_else(|| {
                    Error::Validation("content (mermaid code) is required".to_string())
                })?;
                let title_for_user = title.clone();
                let params = CreateDiagramParams {
                    title,
                    content,
                    diagram_type: input.diagram_type,
                    metadata: input.metadata,
                    workspace_id: None,
                    project_id: None,
                is_personal: input.is_personal,
                };
                let (mut result, scope) = execute_write_with_scope_recovery(
                    &self.client,
                    &self.session,
                    raw_workspace_id.as_deref(),
                    raw_project_id.as_deref(),
                    params,
                    |params, workspace_id, project_id| {
                        params.workspace_id = workspace_id;
                        params.project_id = project_id;
                    },
                    |client, params| async move { client.create_diagram(params).await },
                )
                .await?;
                ensure_write_answered(&result, "diagram")?;
                attach_scope_recovery_metadata(&mut result, &scope);
                let diagram_id = result
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "create_diagram",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Diagram saved successfully.",
                            "note": "Diagram creation is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!(
                    "Diagram created: {} (ID: {}).\nProgress: completed.",
                    one_line(&title_for_user), diagram_id
                );
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "get_diagram" => {
                let diagram_id = input
                    .diagram_id
                    .ok_or_else(|| Error::Validation("diagram_id is required".to_string()))?;
                let diagram_lookup = diagram_id.trim().to_string();
                let diagrams_listing = unless_whole_id(
                    &diagram_lookup,
                    self.client.list_diagrams(
                        workspace_id,
                        project_id,
                        lookup_is_personal,
                        Some(100),
                        input.diagram_type.clone(),
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &DIAGRAM,
                    LookupAction::READ,
                    "get_diagram",
                    None,
                    &diagram_lookup,
                    &diagrams_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = self
                    .client
                    .get_diagram(id)
                    .await
                    .map_err(|error| DIAGRAM.unknown_id(id, error))?;
                let text = format_diagram_detail(&result);
                Ok(found.tool_result(text, result))
            }
            "update_diagram" => {
                let diagram_id = input
                    .diagram_id
                    .ok_or_else(|| Error::Validation("diagram_id is required".to_string()))?;
                let diagram_lookup = diagram_id.trim().to_string();
                let diagrams_listing = unless_whole_id(
                    &diagram_lookup,
                    self.client.list_diagrams(
                        workspace_id,
                        project_id,
                        // `is_personal` is the new visibility here, not a filter.
                        update_lookup_is_personal,
                        Some(100),
                        input.diagram_type.clone(),
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &DIAGRAM,
                    LookupAction::UPDATE,
                    "update_diagram",
                    None,
                    &diagram_lookup,
                    &diagrams_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let params = UpdateDiagramParams {
                    title: input.title,
                    content: input.content,
                    diagram_type: input.diagram_type,
                    metadata: input.metadata,
                    is_personal: explicit_is_personal,
                };
                let mut result = self
                    .client
                    .update_diagram(id, params)
                    .await
                    .map_err(|error| DIAGRAM.unknown_id(id, error))?;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "update_diagram",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Diagram update completed.",
                            "note": "Diagram update is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!("Diagram updated: {}.\nProgress: completed.", id);
                Ok(found.tool_result(text, result))
            }
            "delete_diagram" => {
                let diagram_id = input
                    .diagram_id
                    .ok_or_else(|| Error::Validation("diagram_id is required".to_string()))?;
                let diagram_lookup = diagram_id.trim().to_string();
                let diagrams_listing = unless_whole_id(
                    &diagram_lookup,
                    self.client.list_diagrams(
                        workspace_id,
                        project_id,
                        lookup_is_personal,
                        Some(100),
                        input.diagram_type.clone(),
                    ),
                )
                .await?;
                let found = match resolve_from_collection_lookup(
                    &DIAGRAM,
                    LookupAction::DELETE,
                    "delete_diagram",
                    None,
                    &diagram_lookup,
                    &diagrams_listing,
                )? {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = self
                    .client
                    .delete_diagram(id)
                    .await
                    .map_err(|error| DIAGRAM.unknown_id(id, error))?;
                let text = "Diagram deleted successfully.";
                Ok(found.tool_result(text, result))
            }
            "list_diagrams" => {
                let result = mcp_client::with_list_offset(
                    input.offset,
                    self.client.list_diagrams(
                        workspace_id,
                        project_id,
                        lookup_is_personal,
                        input.limit,
                        input.diagram_type,
                    ),
                )
                .await?;
                let text = format!(
                    "{}\n{}\nExamples: memory(action=\"create_diagram\", diagram_type=\"sequence\", title=\"Auth handoff\", content=\"...\") | memory(action=\"create_diagram\", diagram_type=\"er\", title=\"Billing schema\", content=\"...\")",
                    format_filtered_page("diagrams", &result, input.offset, input.limit),
                    diagram_types_help_suffix()
                );
                Ok(ToolResult::with_structured(text, result))
            }

            // === Doc Actions ===
            "create_doc" => {
                let title = input
                    .title
                    .filter(|title| !title.trim().is_empty())
                    .ok_or_else(|| Error::Validation("title is required".to_string()))?;
                let content = input
                    .content
                    .ok_or_else(|| Error::Validation("content is required".to_string()))?;
                check_doc_content_size(&content)?;
                let title_for_user = title.clone();
                let params = CreateDocParams {
                    title,
                    content,
                    doc_type: input.doc_type,
                    metadata: input.metadata,
                    workspace_id: None,
                    project_id: None,
                is_personal: input.is_personal,
                };
                let (mut result, scope) = execute_write_with_scope_recovery(
                    &self.client,
                    &self.session,
                    raw_workspace_id.as_deref(),
                    raw_project_id.as_deref(),
                    params,
                    |params, workspace_id, project_id| {
                        params.workspace_id = workspace_id;
                        params.project_id = project_id;
                    },
                    |client, params| async move { client.create_doc(params).await },
                )
                .await?;
                ensure_write_answered(&result, "doc")?;
                attach_scope_recovery_metadata(&mut result, &scope);
                let doc_id = result
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "create_doc",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Doc saved successfully.",
                            "note": "Doc creation is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!(
                    "Doc created: {} (ID: {}).\nProgress: completed.",
                    one_line(&title_for_user), doc_id
                );
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }
            "get_doc" => {
                let doc_id = input
                    .doc_id
                    .ok_or_else(|| Error::Validation("doc_id is required".to_string()))?;
                if let Ok(id) = Uuid::parse_str(&doc_id) {
                    // P1 #8 — DocHot warm cache. 1 hr TTL. Doc-id is
                    // the stable key. Title-search path (below) is
                    // not cached — those queries vary too much for
                    // the cache to help.
                    let id_str = id.to_string();
                    let user_scope_token =
                        super::atlas_warm_cache::current_user_scope_token();
                    let scope_hash = if let Some(ws) = workspace_id {
                        super::atlas_warm_cache::scope_hash_for_doc_hot(
                            ws,
                            user_scope_token.as_deref(),
                            project_id,
                            &id_str,
                        )
                    } else {
                        String::new()
                    };
                    let client = self.client.clone();
                    let user_scope_for_fetch = user_scope_token.clone();
                    let result = super::atlas_warm_cache::fetch_or_cache(
                        &self.atlas_layer,
                        mcp_types::atlas_layer::AtlasWarmCacheKind::DocHot,
                        workspace_id,
                        user_scope_for_fetch.as_deref(),
                        project_id,
                        scope_hash,
                        300,
                        || async move { client.get_doc(id).await },
                    )
                    .await;
                    let mut result = match result {
                        Ok(result) => result,
                        Err(error) if is_not_found_error(&error) => {
                            if let Some(elsewhere) =
                                self.read_elsewhere(&DOC, id, workspace_id).await
                            {
                                return Ok(elsewhere);
                            }
                            return Err(DOC.unknown_id_after_probe(id, error));
                        }
                        Err(error) => return Err(error),
                    };
                    let text = show_doc(&mut result, input.offset, input.max_chars);
                    consume_grounding_memory_tool(&self.session).await;
                    return Ok(ToolResult::with_structured(text, result));
                }

                let query = doc_id.trim();
                if query.is_empty() {
                    return Err(Error::Validation("doc_id is required".to_string()));
                }
                if lookup::id_prefix(query).is_some() {
                    // The start of an id, as agents quote docs: matched among
                    // the docs listed for the caller.
                    let listed =
                        listed_docs(&self.client, workspace_id, project_id, None, None).await?;
                    let found = match resolve_memory_reference(
                        &DOC,
                        LookupAction::READ,
                        "get_doc",
                        None,
                        query,
                        &lookup::candidates_from_items(&listed, DOC.title_fields),
                    )? {
                        Lookup::Found(found) => found,
                        Lookup::Candidates(candidates) => return Ok(candidates),
                    };
                    let mut result = self
                        .client
                        .get_doc(found.id)
                        .await
                        .map_err(|error| DOC.unknown_id(found.id, error))?;
                    let text = show_doc(&mut result, input.offset, input.max_chars);
                    consume_grounding_memory_tool(&self.session).await;
                    return Ok(ToolResult::with_structured(text, result));
                }

                let matches = search_docs_by_title(
                    &self.client,
                    workspace_id,
                    project_id,
                    None,
                    None,
                    query,
                    input.limit,
                )
                .await?;

                if matches.is_empty() {
                    return Err(DOC.names_nothing(query, lookup::OtherKinds::Unchecked));
                }

                // The rule every reference follows (see `lookup`): one doc
                // whose title holds every word of the query is opened, and
                // anything less gets the match list below.
                let named = lookup::resolve(
                    query,
                    &lookup::candidates_from_items(&matches, DOC.title_fields),
                    DOC.kind,
                    false,
                )
                .found(DOC.kind, query);
                if let Some(found) = named {
                    let mut result = self
                        .client
                        .get_doc(found.id)
                        .await
                        .map_err(|error| DOC.unknown_id(found.id, error))?;
                    carry_linked_label(&mut result, &matches, found.id);
                    let text = format!(
                        "Resolved doc query \"{}\" to doc ID {}.\n\n{}",
                        query,
                        found.id,
                        show_doc(&mut result, input.offset, input.max_chars)
                    );
                    found.annotate(&mut result);
                    consume_grounding_memory_tool(&self.session).await;
                    return Ok(ToolResult::with_structured(text, result));
                }

                let text = format_doc_matches(query, &matches);
                let mut matches = matches;
                matches.iter_mut().for_each(slim_listed_doc);
                let structured = serde_json::json!({
                    "query": query,
                    "matches": matches,
                });
                consume_grounding_memory_tool(&self.session).await;
                Ok(ToolResult::with_structured(text, structured))
            }
            "update_doc" => {
                let doc_id = input
                    .doc_id
                    .ok_or_else(|| Error::Validation("doc_id is required".to_string()))?;
                let found = match resolve_doc_uuid_for_action(
                    &self.client,
                    workspace_id,
                    project_id,
                    doc_id.trim(),
                    // `doc_type` and `is_personal` are the new values here, not filters.
                    None,
                    update_lookup_is_personal,
                    LookupAction::UPDATE,
                    "update_doc",
                )
                .await?
                {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let applied_ops = input.ops.as_ref().map(Vec::len);
                let content = match (input.content, input.ops) {
                    (Some(_), Some(_)) => {
                        return Err(Error::Validation(
                            "update_doc takes either content (the whole new document) or ops \
                             (edits to the current content), not both"
                                .to_string(),
                        ))
                    }
                    (content, None) => content,
                    (None, Some(ops)) => {
                        // Read the current content directly (not the warm
                        // doc cache) so the edits apply to what is stored.
                        // The API has no update precondition, so a write
                        // landing between this read and the update below
                        // (a few milliseconds) would be overwritten.
                        let current = self
                            .client
                            .get_doc(id)
                            .await
                            .map_err(|error| DOC.unknown_id(id, error))?;
                        let current_content = current
                            .get("content")
                            .or_else(|| current.get("data").and_then(|data| data.get("content")))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        Some(super::doc_ops::apply_doc_ops(current_content, &ops)?)
                    }
                };
                if let Some(content) = content.as_deref() {
                    check_doc_content_size(content)?;
                }
                let length = content.as_deref().map(|content| content.chars().count());
                let params = UpdateDocParams {
                    title: input.title,
                    content,
                    doc_type: input.doc_type,
                    is_personal: explicit_is_personal,
                };
                let mut result = self
                    .client
                    .update_doc(id, params)
                    .await
                    .map_err(|error| DOC.unknown_id(id, error))?;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "update_doc",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Doc update completed.",
                            "note": "Doc update is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = updated_doc_text(id, &result, applied_ops, length);
                Ok(found.tool_result(text, result))
            }
            "delete_doc" => {
                let doc_id = input
                    .doc_id
                    .ok_or_else(|| Error::Validation("doc_id is required".to_string()))?;
                let found = match resolve_doc_uuid_for_action(
                    &self.client,
                    workspace_id,
                    project_id,
                    doc_id.trim(),
                    input.doc_type.as_deref(),
                    lookup_is_personal,
                    LookupAction::DELETE,
                    "delete_doc",
                )
                .await?
                {
                    Lookup::Found(found) => found,
                    Lookup::Candidates(candidates) => return Ok(candidates),
                };
                let id = found.id;
                let result = self
                    .client
                    .delete_doc(id)
                    .await
                    .map_err(|error| DOC.unknown_id(id, error))?;
                let text = "Doc deleted successfully.";
                Ok(found.tool_result(text, result))
            }
            "list_docs" => {
                if let Some(query) = input.query.as_deref() {
                    let trimmed = query.trim();
                    if !trimmed.is_empty() {
                        // Boxed as in `search_docs_by_title`.
                        let FoundDocs { docs: matches, looked_through, .. } =
                            Box::pin(search_docs_by_title_reporting(
                                &self.client,
                                workspace_id,
                                project_id,
                                input.doc_type.as_deref(),
                                lookup_is_personal,
                                trimmed,
                                input.limit,
                                DocBodies::LeftOut,
                            ))
                            .await?;
                        let mut text = if matches.is_empty() {
                            format!(
                                "No docs found matching \"{}\". Use list_docs without query to browse all.",
                                trimmed
                            )
                        } else {
                            format_doc_matches(trimmed, &matches)
                        };
                        let mut structured = serde_json::json!({
                            "query": trimmed,
                            "matches": matches
                        });
                        if let Some(read) = looked_through {
                            text = format!("{text}\n{}", docs_read_in_part(read));
                            structured["looked_through"] = read.into();
                        }
                        if let Some(matches) = structured["matches"].as_array_mut() {
                            matches.iter_mut().for_each(slim_listed_doc);
                        }
                        return Ok(ToolResult::with_structured(text, structured));
                    }
                }

                let mut result = match mcp_client::with_list_offset(
                    input.offset,
                    self.client.list_doc_summaries(
                        workspace_id,
                        project_id,
                        input.doc_type,
                        lookup_is_personal,
                        None,
                        input.limit,
                    ),
                )
                .await
                {
                    Ok(r) => r,
                    Err(err) if super::workspace_drift::is_workspace_access_error(&err) => {
                        return Ok(super::workspace_drift::drift_collection_result(
                            "docs",
                            workspace_id,
                            None,
                        ));
                    }
                    Err(err) => return Err(err),
                };
                let text = format_filtered_page("docs", &result, input.offset, input.limit);
                slim_listed_docs(&mut result);
                Ok(ToolResult::with_structured(text, result))
            }
            "create_roadmap" => {
                let title = input
                    .title
                    .ok_or_else(|| Error::Validation("title is required".to_string()))?;
                let roadmap_title = title.clone();
                let milestones = input.milestones.map(|ms| {
                    ms.into_iter()
                        .filter_map(|v| serde_json::from_value::<RoadmapMilestone>(v).ok())
                        .collect()
                });
                let params = CreateRoadmapParams {
                    title,
                    milestones,
                    workspace_id: None,
                    project_id: None,
                is_personal: input.is_personal,
                };
                let (mut result, scope) = execute_write_with_scope_recovery(
                    &self.client,
                    &self.session,
                    raw_workspace_id.as_deref(),
                    raw_project_id.as_deref(),
                    params,
                    |params, workspace_id, project_id| {
                        params.workspace_id = workspace_id;
                        params.project_id = project_id;
                    },
                    |client, params| async move { client.create_roadmap(params).await },
                )
                .await?;
                ensure_write_answered(&result, "roadmap")?;
                attach_scope_recovery_metadata(&mut result, &scope);
                let roadmap_id = result
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "operation_status".to_string(),
                        serde_json::json!({
                            "operation": "create_roadmap",
                            "state": "completed"
                        }),
                    );
                    obj.insert(
                        "user_visibility_hint".to_string(),
                        serde_json::json!({
                            "announce_now": "Roadmap saved successfully.",
                            "note": "Roadmap creation is synchronous and complete when this response is returned."
                        }),
                    );
                }
                let text = format!(
                    "Roadmap created: {} (ID: {}).\nProgress: completed.",
                    one_line(&roadmap_title), roadmap_id
                );
                let mut output = ToolResult::with_structured(text, result);
                if let Some(note) = scope.note {
                    output = output.with_prefix(format!("{}\n", note));
                }
                Ok(output)
            }

            // === Transcript Actions ===
            "list_transcripts" => {
                let mut result = mcp_client::with_list_offset(
                    input.offset,
                    self.client.list_transcripts(
                        workspace_id,
                        project_id,
                        input.session_id,
                        input.client_name,
                        input.started_after,
                        input.started_before,
                        input.limit,
                    ),
                )
                .await?;
                let text = format_collection_page("transcripts", &result, input.offset, input.limit);
                // Three listed conversations came to 435 KB.
                drop_matched_conversations(&mut result);
                Ok(ToolResult::with_structured(text, result))
            }
            "get_transcript" => {
                let transcript_id = input
                    .transcript_id
                    .ok_or_else(|| Error::Validation("transcript_id is required".to_string()))?;
                let id = Uuid::parse_str(&transcript_id)
                    .map_err(|_| Error::Validation("Invalid transcript_id UUID".to_string()))?;
                let mut result = self.client.get_transcript(id).await?;
                consume_grounding_memory_tool(&self.session).await;
                let text =
                    show_transcript(&mut result, input.offset, input.limit, input.max_chars);
                Ok(ToolResult::with_structured(text, result))
            }
            "search_transcripts" => {
                let query = input
                    .query
                    .ok_or_else(|| Error::Validation("query is required".to_string()))?;
                // The search has no offset: fetch through the page plus one
                // row, to know whether more follow, and cut the page out
                // (#462). Only a first page is cached or enriched.
                let offset = input.offset.unwrap_or(0).max(0) as usize;
                let page_size =
                    input.limit.unwrap_or(10).clamp(1, TRANSCRIPT_SEARCH_MAX as i64) as usize;
                let fetch = (offset + page_size + 1).min(TRANSCRIPT_SEARCH_MAX);
                let caller_cache_identity = current_memory_cache_identity();
                let atlas_search_provider = caller_cache_identity
                    .as_ref()
                    .filter(|_| offset == 0)
                    .and_then(|_| self.atlas_layer.search());
                let cache_key = transcripts_search_cache_key_for_caller(
                    caller_cache_identity.as_deref(),
                    workspace_id,
                    project_id,
                    &query,
                    input.limit,
                    atlas_search_provider.is_some(),
                )
                .filter(|_| offset == 0);
                if let Some(cache_key) = cache_key.as_deref() {
                    if let Some((cached_text, cached_structured)) =
                        transcripts_search_cache().get(cache_key)
                    {
                        tracing::debug!("transcripts search cache hit");
                        let marked = format!(
                            "[TRANSCRIPTS_CACHED] Same transcripts search as the previous \
                             identical call (<{}s ago); returning cached result. \
                             Change query/limit to refresh.\n\n{}",
                            TRANSCRIPTS_SEARCH_CACHE_TTL.as_secs(),
                            cached_text
                        );
                        return Ok(ToolResult::with_structured(marked, cached_structured));
                    }
                }
                let params = SearchTranscriptsParams {
                    query: query.clone(),
                    limit: Some(fetch as i64),
                    workspace_id,
                    project_id,
                };
                let mut result = self.client.search_transcripts(params).await?;
                let page_heading =
                    page_transcript_matches(&mut result, offset, page_size, input.limit);

                // P1 #10 — Atlas Search Lucene enrichment. PG full-text
                // doesn't fuzzy-match (typos miss); Atlas Search adds
                // typo-tolerance + faceted filtering. Best-effort:
                // when the search provider is available we issue a
                // parallel fuzzy_text_search over the same scope and
                // attach the hits as `atlas_search_hits` on the
                // structured response. The PG result remains the
                // primary user-facing list — Atlas hits are
                // supplementary so a degraded Atlas layer never
                // worsens the response. 250 ms hard wall-clock cap on
                // the Atlas call so a slow Atlas Search never delays
                // the response (analogous to atlas_warm_cache's
                // 50 ms try_lookup cap; lesson 53be7d19).
                enrich_transcript_search_with_atlas(
                    atlas_search_provider,
                    caller_cache_identity.as_deref(),
                    workspace_id,
                    project_id,
                    &query,
                    input.limit,
                    &mut result,
                )
                .await;

                let atlas_count = result
                    .get("atlas_search_hits")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let mut text = page_heading;
                if atlas_count > 0 {
                    text.push_str(&format!(" (+{atlas_count} fuzzy hit(s))"));
                }
                // Each match, so get_transcript can follow (#390).
                text.push_str(&format_transcript_matches(&result, &query, offset));
                drop_matched_conversations(&mut result);
                if let Some(cache_key) = cache_key {
                    put_transcripts_search_cache(
                        caller_cache_identity.as_deref(),
                        cache_key,
                        (text.clone(), result.clone()),
                    );
                }
                Ok(ToolResult::with_structured(text, result))
            }
            "delete_transcript" => {
                let transcript_id = input
                    .transcript_id
                    .ok_or_else(|| Error::Validation("transcript_id is required".to_string()))?;
                let id = Uuid::parse_str(&transcript_id)
                    .map_err(|_| Error::Validation("Invalid transcript_id UUID".to_string()))?;
                let result = self.client.delete_transcript(id).await?;
                Ok(ToolResult::with_structured(
                    "Transcript deleted successfully.".to_string(),
                    result,
                ))
            }
            "search_archive" => {
                let workspace_id = workspace_id.ok_or_else(|| {
                    Error::Validation(
                        "search_archive requires a resolved workspace_id".to_string(),
                    )
                })?;
                let limit = input.limit.unwrap_or(20).max(1).min(50) as usize;
                let query_text = input.query.unwrap_or_default();

                if let Some(provider) = self.acceleration_layer.archive() {
                    use mcp_types::acceleration_layer::{
                        AccelerationArchiveCollection, AccelerationArchiveScope,
                    };
                    // Searched under the gateway's service token: only a
                    // scope the caller can read.
                    if !super::caller_access::caller_can_read(
                        &self.client,
                        workspace_id,
                        project_id,
                    )
                    .await?
                    {
                        return Ok(ToolResult::error(
                            super::caller_access::no_access_message(workspace_id, project_id),
                        ));
                    }
                    let mut scope = AccelerationArchiveScope::new(workspace_id);
                    scope.project_id = project_id;
                    if let Some(scope_str) = input.scope.as_deref() {
                        if let Some(collection) = match scope_str.to_ascii_lowercase().as_str() {
                            "transcripts" => Some(AccelerationArchiveCollection::Transcripts),
                            "decisions" => Some(AccelerationArchiveCollection::Decisions),
                            "lessons" => Some(AccelerationArchiveCollection::Lessons),
                            "docs" => Some(AccelerationArchiveCollection::Docs),
                            "qa_questions" => Some(AccelerationArchiveCollection::QaQuestions),
                            "qa_answers" => Some(AccelerationArchiveCollection::QaAnswers),
                            "qa_kb_items" => Some(AccelerationArchiveCollection::QaKbItems),
                            _ => None,
                        } {
                            scope.collection = Some(collection);
                        }
                    }

                    let started = std::time::Instant::now();
                    let hits = match provider.search_archive(&query_text, &scope, limit).await {
                        Ok(hits) => hits,
                        Err(error) => {
                            tracing::warn!(error = %error, "acceleration-archive: provider call failed");
                            return Ok(ToolResult::with_structured(
                                format!("[ARCHIVE] error: {}", error),
                                serde_json::json!({
                                    "stages_used": ["archive"],
                                    "error": error.to_string(),
                                    "results": [],
                                }),
                            ));
                        }
                    };
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let count = hits.len();
                    let degraded_count = hits.iter().filter(|hit| hit.degraded).count();
                    let header = if count == 0 {
                        format!(
                            "[ARCHIVE] 0 archived hits for `{}` ({}ms; archive_manifest may be empty)",
                            query_text.trim(),
                            elapsed_ms
                        )
                    } else {
                        let lines: Vec<String> = hits
                            .iter()
                            .take(10)
                            .enumerate()
                            .map(|(i, hit)| {
                                let archived = hit
                                    .archived_at
                                    .map(|time| time.to_rfc3339())
                                    .unwrap_or_else(|| "<unknown>".to_string());
                                let score = hit
                                    .score
                                    .map(|score| format!(" score {:.3}", score))
                                    .unwrap_or_default();
                                let degraded = if hit.degraded { " degraded" } else { "" };
                                format!(
                                    "  {}. [{}] {} (archived {}{}{})",
                                    i + 1,
                                    hit.collection.as_str(),
                                    hit.title.as_deref().unwrap_or("(untitled)"),
                                    archived,
                                    score,
                                    degraded
                                )
                            })
                            .collect();
                        format!(
                            "[ARCHIVE] {} hit(s) for `{}` ({}ms{})\n{}",
                            count,
                            query_text.trim(),
                            elapsed_ms,
                            if degraded_count > 0 {
                                format!("; {} degraded", degraded_count)
                            } else {
                                String::new()
                            },
                            lines.join("\n")
                        )
                    };
                    let results: Vec<serde_json::Value> = hits
                        .iter()
                        .map(|hit| {
                            serde_json::json!({
                                "id": hit.id,
                                "subject_id": hit.subject_id,
                                "collection": hit.collection.as_str(),
                                "title": hit.title,
                                "snippet": hit.snippet,
                                "archived_at": hit.archived_at.map(|time| time.to_rfc3339()),
                                "score": hit.score,
                                "degraded": hit.degraded,
                                "note": hit.note,
                                "origin": "archive",
                            })
                        })
                        .collect();

                    return Ok(ToolResult::with_structured(
                        header,
                        serde_json::json!({
                            "stages_used": ["archive"],
                            "available": true,
                            "query": query_text,
                            "elapsed_ms": elapsed_ms,
                            "result_count": count,
                            "degraded_count": degraded_count,
                            "results": results,
                            "marker": "[ARCHIVE]",
                        }),
                    ));
                }

                // Temporary compatibility fallback: Atlas Online
                // Archive remains available only during migration
                // canaries. The preferred provider above reads
                // Postgres archive_manifest + object storage.
                use mcp_types::atlas_layer::AtlasArchiveScope;
                let provider = match self.atlas_layer.archive() {
                    Some(p) => p,
                    None => {
                        let note = if self.acceleration_layer.is_enabled()
                            || self.atlas_layer.is_enabled()
                        {
                            "[ARCHIVE] disabled (archive provider unavailable for this deployment)"
                        } else {
                            "[ARCHIVE] disabled (this deployment does not include archive search; \
                             only available on hosted/remote deployments)"
                        };
                        return Ok(ToolResult::with_structured(
                            note,
                            serde_json::json!({
                                "stages_used": ["archive"],
                                "available": false,
                                "results": [],
                                "marker": "[ARCHIVE]",
                            }),
                        ));
                    }
                };
                metrics::counter!(
                    "archive_search_atlas_fallback_total",
                    "source" => "memory_search_archive",
                )
                .increment(1);
                let mut scope = AtlasArchiveScope::new(workspace_id);
                if let Some(scope_str) = input.scope.as_deref() {
                    if let Some(coll) = match scope_str.to_ascii_lowercase().as_str() {
                        "transcripts" => Some(mcp_types::atlas_layer::AtlasSearchCollection::Transcripts),
                        "decisions" => Some(mcp_types::atlas_layer::AtlasSearchCollection::Decisions),
                        "lessons" => Some(mcp_types::atlas_layer::AtlasSearchCollection::Lessons),
                        "docs" => Some(mcp_types::atlas_layer::AtlasSearchCollection::Docs),
                        "qa_questions" => Some(mcp_types::atlas_layer::AtlasSearchCollection::QaQuestions),
                        "qa_answers" => Some(mcp_types::atlas_layer::AtlasSearchCollection::QaAnswers),
                        "qa_kb_items" => Some(mcp_types::atlas_layer::AtlasSearchCollection::QaKbItems),
                        _ => None,
                    } {
                        scope.collection = Some(coll);
                    }
                }

                let started = std::time::Instant::now();
                let hits = match provider.search_archive(&query_text, &scope, limit).await {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!(error = %e, "atlas-archive: provider call failed");
                        return Ok(ToolResult::with_structured(
                            format!("[ARCHIVE] error: {}", e),
                            serde_json::json!({
                                "stages_used": ["atlas_online_archive"],
                                "error": e.to_string(),
                                "results": [],
                            }),
                        ));
                    }
                };
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let count = hits.len();

                let header = if count == 0 {
                    format!(
                        "[ARCHIVE] 0 archived hits for `{}` ({}ms; archive may be empty until A5 nightly trigger has run)",
                        query_text.trim(),
                        elapsed_ms
                    )
                } else {
                    let lines: Vec<String> = hits
                        .iter()
                        .take(10)
                        .enumerate()
                        .map(|(i, h)| {
                            let archived = h
                                .archived_at
                                .map(|t| t.to_rfc3339())
                                .unwrap_or_else(|| "<unknown>".to_string());
                            let score = h
                                .score
                                .map(|s| format!(" score {:.3}", s))
                                .unwrap_or_default();
                            format!(
                                "  {}. [{}] {} (archived {}{})",
                                i + 1,
                                h.collection.as_str(),
                                h.title.as_deref().unwrap_or("(untitled)"),
                                archived,
                                score
                            )
                        })
                        .collect();
                    format!(
                        "[ARCHIVE] {} hit(s) for `{}` ({}ms)\n{}",
                        count,
                        query_text.trim(),
                        elapsed_ms,
                        lines.join("\n")
                    )
                };

                let results: Vec<serde_json::Value> = hits
                    .iter()
                    .map(|h| {
                        serde_json::json!({
                            "id": h.id,
                            "collection": h.collection.as_str(),
                            "title": h.title,
                            "snippet": h.snippet,
                            "archived_at": h.archived_at.map(|t| t.to_rfc3339()),
                            "score": h.score,
                            "origin": "atlas_online_archive",
                        })
                    })
                    .collect();

                Ok(ToolResult::with_structured(
                    header,
                    serde_json::json!({
                        "stages_used": ["atlas_online_archive"],
                        "available": true,
                        "query": query_text,
                        "elapsed_ms": elapsed_ms,
                        "result_count": count,
                        "results": results,
                    }),
                ))
            }

            // === Timeline & Summary ===
            "timeline" => {
                let result = self.client.memory_timeline(workspace_id).await?;
                let text = format_memory_timeline(&result, input.limit);
                Ok(ToolResult::with_structured(text, result))
            }
            "summary" => {
                let result = self.client.memory_summary(workspace_id).await?;
                let text = format_memory_summary(&result);
                Ok(ToolResult::with_structured(text, result))
            }

            // === Team Actions ===
            "team_tasks" => {
                check_team_page(input.offset, input.limit)?;
                let mut items = self
                    .fetch_team_entity("team_tasks", explicit_workspace_id, |client, ws_id| {
                        let status = input.task_status.clone();
                        let limit = team_fetch_limit(input.offset, input.limit);
                        let filters = mcp_client::TaskListFilters {
                            query: input.query.clone(),
                            priority: input.priority.clone(),
                            is_personal: Some(false),
                            created_after: input.created_after.clone(),
                            created_before: input.created_before.clone(),
                            completed_after: input.completed_after.clone(),
                            completed_before: input.completed_before.clone(),
                            due_after: input.due_after.clone(),
                            due_before: input.due_before.clone(),
                        };
                        Box::pin(async move {
                            client
                                .list_tasks_filtered(
                                    Some(ws_id),
                                    None,
                                    input_plan_id,
                                    status,
                                    limit,
                                    &filters,
                                )
                                .await
                        })
                    })
                    .await?;
                keep_team_page(&mut items, input.offset, input.limit);
                let text = format_team_page("team tasks", &items, input.offset, input.limit);
                Ok(ToolResult::with_structured(text, items))
            }
            "team_todos" => {
                check_team_page(input.offset, input.limit)?;
                let mut items = self
                    .fetch_team_entity("team_todos", explicit_workspace_id, |client, ws_id| {
                        let status = input.todo_status.clone();
                        let priority = input.todo_priority.clone();
                        let query = input.query.clone();
                        let created_after = input.created_after.clone();
                        let created_before = input.created_before.clone();
                        let updated_after = input.updated_after.clone();
                        let updated_before = input.updated_before.clone();
                        let due_after = input.due_after.clone();
                        let due_before = input.due_before.clone();
                        let completed_after = input.completed_after.clone();
                        let completed_before = input.completed_before.clone();
                        let limit = team_fetch_limit(input.offset, input.limit);
                        Box::pin(async move {
                            client
                                .list_todos(ListTodosParams {
                                    workspace_id: Some(ws_id),
                                    project_id: None,
                                    status,
                                    priority,
                                    is_personal: None,
                                    scope: Some("team".to_string()),
                                    query,
                                    created_after,
                                    created_before,
                                    updated_after,
                                    updated_before,
                                    due_after,
                                    due_before,
                                    completed_after,
                                    completed_before,
                                    limit,
                                    page: None,
                                })
                                .await
                        })
                    })
                    .await?;
                keep_team_page(&mut items, input.offset, input.limit);
                let text = format_team_page("team todos", &items, input.offset, input.limit);
                Ok(ToolResult::with_structured(text, items))
            }
            "team_diagrams" => {
                check_team_page(input.offset, input.limit)?;
                let mut items = self
                    .fetch_team_entity("team_diagrams", explicit_workspace_id, |client, ws_id| {
                        let limit = team_fetch_limit(input.offset, input.limit);
                        let diagram_type = input.diagram_type.clone();
                        Box::pin(async move {
                            client
                                .list_diagrams(Some(ws_id), None, Some(false), limit, diagram_type)
                                .await
                        })
                    })
                    .await?;
                keep_team_page(&mut items, input.offset, input.limit);
                let text = format_team_page("team diagrams", &items, input.offset, input.limit);
                Ok(ToolResult::with_structured(text, items))
            }
            "team_docs" => {
                check_team_page(input.offset, input.limit)?;
                let mut items = self
                    .fetch_team_entity("team_docs", explicit_workspace_id, |client, ws_id| {
                        let doc_type = input.doc_type.clone();
                        let limit = team_fetch_limit(input.offset, input.limit);
                        Box::pin(async move {
                            client
                                .list_doc_summaries(
                                    Some(ws_id),
                                    None,
                                    doc_type,
                                    Some(false),
                                    None,
                                    limit,
                                )
                                .await
                        })
                    })
                    .await?;
                keep_team_page(&mut items, input.offset, input.limit);
                let text = format_team_page("team docs", &items, input.offset, input.limit);
                slim_listed_docs(&mut items);
                Ok(ToolResult::with_structured(text, items))
            }
            "team_discussions" => {
                if explicit_workspace_id.is_none() && !self.session.team_features_enabled().await {
                    return Err(team_mode_required_error("team_discussions", true));
                }
                let query = input.query.clone();
                let limit = input.limit;
                let discussions = if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
                    self.client.search_team_discussions(&q, limit).await?
                } else {
                    self.client
                        .list_team_discussions(workspace_id, project_id, limit)
                        .await?
                };
                let payload = serde_json::json!({ "items": discussions });
                let text = format_collection("team discussions", &payload);
                Ok(ToolResult::with_structured(text, payload))
            }
            "team_transcript_topics" => {
                let query = input.query.ok_or_else(|| {
                    Error::Validation(
                        "query is required for team_transcript_topics (metadata-only; transcript content is never shared)".to_string(),
                    )
                })?;
                if !self.session.team_features_enabled().await {
                    return Err(team_mode_required_error("team_transcript_topics", false));
                }
                let signals = self
                    .client
                    .search_transcript_topic_signals(&query, input.limit.or(Some(10)))
                    .await?;
                for signal in &signals {
                    debug_assert!(
                        !signal.content_shared,
                        "transcript topic signals must never include shared content"
                    );
                }
                let payload = serde_json::json!({
                    "items": signals,
                    "content_shared": false,
                    "privacy": "metadata_only",
                });
                let text = if signals.is_empty() {
                    format!(
                        "No team-visible topic signals found for '{}'. Transcript bodies remain private.",
                        query
                    )
                } else {
                    format!(
                        "Found {} metadata-only transcript topic signal(s) for '{}'. Transcript content is never shared.",
                        signals.len(),
                        query
                    )
                };
                Ok(ToolResult::with_structured(text, payload))
            }

            // === Legacy alias ===
            "create" => {
                // Redirect to create_node for backwards compatibility
                let node_type = input.node_type.ok_or_else(|| {
                    Error::Validation("node_type is required for create".to_string())
                })?;
                let title = input
                    .title
                    .ok_or_else(|| Error::Validation("title is required for create".to_string()))?;
                let create_input = CreateMemoryNodeInput {
                    node_type,
                    title,
                    content: input.content,
                    workspace_id: input.workspace_id,
                    project_id: input.project_id,
                    metadata: input.metadata,
                    is_personal: input.is_personal,
                };
                let tool = CreateMemoryNodeTool::new(self.client.clone(), self.session.clone());
                tool.execute(serde_json::to_value(&create_input).unwrap())
                    .await
            }

            _ => Err(Error::Validation(format!(
                "Unknown action: {}. Available actions: search, create_node, get_node, update_node, list_nodes, supersede_node, decisions, create_decision, decision_action, timeline, summary, create_event, get_event, update_event, distill_event, list_events, import_batch, create_task, get_task, update_task, list_tasks, reorder_tasks, create_todo, get_todo, update_todo, complete_todo, list_todos, create_diagram, get_diagram, update_diagram, list_diagrams, create_doc, get_doc, update_doc, list_docs, create_roadmap, list_transcripts, get_transcript, search_transcripts, search_archive, team_tasks, team_todos, team_diagrams, team_docs, team_discussions, team_transcript_topics.",
                input.action
            ))),
        }
    }
}

#[async_trait]
impl ToolHandler for MemoryTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let (input, note) = drop_unknown_read_project(&self.client, input).await;
        let output = self.execute_action(input).await?;
        Ok(match note {
            Some(note) => output.with_prefix(format!("{note}\n")),
            None => output,
        })
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "memory".to_string(),
            title: "Memory Operations".to_string(),
            description: MEMORY_TOOL_DESCRIPTION.to_string(),
            category: ToolCategory::Memory,
            annotations: ToolAnnotations::destructive(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        let all_actions = &[
            // Node actions
            "search",
            "create_node",
            "get_node",
            "update_node",
            "delete_node",
            "list_nodes",
            "supersede_node",
            "decisions",
            "create_decision",
            "decision_action",
            "timeline",
            "summary",
            // Event actions
            "create_event",
            "get_event",
            "update_event",
            "delete_event",
            "distill_event",
            "list_events",
            "import_batch",
            // Task actions
            "create_task",
            "get_task",
            "update_task",
            "delete_task",
            "list_tasks",
            "reorder_tasks",
            // Todo actions
            "create_todo",
            "list_todos",
            "get_todo",
            "update_todo",
            "delete_todo",
            "complete_todo",
            // Diagram actions
            "create_diagram",
            "list_diagrams",
            "get_diagram",
            "update_diagram",
            "delete_diagram",
            // Doc actions
            "create_doc",
            "list_docs",
            "get_doc",
            "update_doc",
            "delete_doc",
            "create_roadmap",
            // Transcript actions
            "list_transcripts",
            "get_transcript",
            "search_transcripts",
            "search_archive",
            "delete_transcript",
            // Team actions
            "team_tasks",
            "team_todos",
            "team_diagrams",
            "team_docs",
            "team_discussions",
            "team_transcript_topics",
        ];

        SchemaBuilder::new()
            .description("Memory operations")
            .string_enum(
                "action",
                &crate::schema::with_reference_topic("Operation to perform", "memory"),
                all_actions,
                true,
            )
            // Common fields
            .string(
                "query",
                "Search words",
                false,
            )
            .string(
                "scope",
                "list_todos: all, personal or team. create_decision: what it covers",
                false,
            )
            .uuid(
                "workspace_id",
                "UUID from init or context; every task action needs it",
                false,
            )
            .uuid(
                "project_id",
                "UUID from init or context",
                false,
            )
            .string(
                "target_project",
                "A project by name, instead of project_id",
                false,
            )
            .integer("limit", "", false)
            // Node fields
            .string_enum("node_type", "", VALID_NODE_TYPES, false)
            .string(
                "node_id",
                "Id or title",
                false,
            )
            .boolean(
                "delete_all",
                "For delete_node/delete_event: delete ALL exact-title matches of node_id/event_id in one call (bulk-remove duplicates) instead of erroring on ambiguity.",
                false,
            )
            .string("title", "", false)
            .string("content", "Of a doc (up to about 2 MB), todo, event or node. To change a doc prefer ops", false)
            .property("ops", super::doc_ops::doc_ops_schema(), false)
            .string(
                "new_content",
                "For supersede_node",
                false,
            )
            .string("reason", "supersede_node, decision_action", false)
            // Decision fields
            .string(
                "category",
                "Of a decision",
                false,
            )
            .string_enum(
                "sort",
                "decisions",
                DECISION_SORTS,
                false,
            )
            .string_enum(
                "status",
                "decisions: filter, default active",
                DECISION_STATUSES,
                false,
            )
            .string(
                "since",
                "decisions: ISO 8601",
                false,
            )
            .integer(
                "offset",
                "For get_doc: the character to start from",
                false,
            )
            .integer(
                "max_chars",
                "get_doc: characters to show, default 40,000, at most 200,000",
                false,
            )
            .string("source", "decisions: filter", false)
            .string(
                "rationale",
                "create_decision: why",
                false,
            )
            .property(
                "alternatives",
                serde_json::json!({
                    "type": "array",
                    "description": "create_decision: options turned down: text or {option, rejected_reason}",
                    "items": {"anyOf": [{"type": "string"}, {"type": "object"}]}
                }),
                false,
            )
            .number(
                "confidence",
                "create_decision: 0.0-1.0",
                false,
            )
            .string(
                "supersedes",
                "create_decision: the decision it replaces, by id or title",
                false,
            )
            .string(
                "decision_id",
                "decision_action: id or title",
                false,
            )
            .string_enum(
                "decision_action",
                "For decision_action. kept and broken say whether your work followed it (reason: what you did)",
                mcp_client::DECISION_ACTIONS,
                false,
            )
            .string("url", "decision_action=kept or broken: the pull request", false)
            .string(
                "successor_id",
                "decision_action=supersede or choose_successor: id or title",
                false,
            )
            // Event fields
            .string_enum(
                "event_type",
                "Not for plans: session(capture_plan)",
                VALID_EVENT_TYPES,
                false,
            )
            .string(
                "event_id",
                "Id or title",
                false,
            )
            .array(
                "events",
                "For import_batch",
                "object",
                false,
            )
            // Task fields
            .string(
                "task_id",
                "Id or title",
                false,
            )
            .string(
                "description",
                "Of a task: what to do and how it is verified. A todo uses content",
                false,
            )
            .string("priority", "Of a task: low, medium, high or urgent", false)
            .string_enum("task_status", "", VALID_TASK_STATUSES, false)
            .uuid(
                "plan_id",
                "The plan a task belongs to",
                false,
            )
            .string(
                "plan_step_id",
                "The plan step a task carries out",
                false,
            )
            .array("tags", "", "string", false)
            .string("blocked_reason", "update_task", false)
            .array(
                "code_refs",
                "update_task: [{file_path, symbol_name?, line_range?}]",
                "object",
                false,
            )
            .integer("order", "Of a task", false)
            .array(
                "task_ids",
                "For reorder_tasks",
                "string",
                false,
            )
            // Todo fields
            .string(
                "todo_id",
                "Id or title",
                false,
            )
            .string_enum(
                "todo_priority",
                "",
                VALID_TODO_PRIORITIES,
                false,
            )
            .string("todo_status", "pending or completed", false)
            .string("due_at", "ISO 8601 with a time, e.g. 2027-01-05T17:00:00Z", false)
            .boolean("clear_due_at", "update_todo: remove the due date", false)
            .string("created_after", "ISO 8601", false)
            .string("created_before", "ISO 8601", false)
            .string("updated_after", "ISO 8601", false)
            .string("updated_before", "ISO 8601", false)
            .string("due_after", "ISO 8601", false)
            .string("due_before", "ISO 8601", false)
            .string("completed_after", "ISO 8601", false)
            .string("completed_before", "ISO 8601", false)
            // Diagram fields
            .string(
                "diagram_id",
                "Id or title",
                false,
            )
            .string_enum(
                "diagram_type",
                "",
                VALID_DIAGRAM_TYPES,
                false,
            )
            // Doc fields
            .string("doc_id", "Id or title", false)
            .string_enum("doc_type", "", VALID_DOC_TYPES, false)
            .array(
                "milestones",
                "For create_roadmap",
                "object",
                false,
            )
            // Transcript fields
            .uuid(
                "transcript_id",
                "UUID",
                false,
            )
            .string("session_id", "list_transcripts", false)
            .string("client_name", "list_transcripts", false)
            .string(
                "started_after",
                "list_transcripts: ISO 8601",
                false,
            )
            .string(
                "started_before",
                "list_transcripts: ISO 8601",
                false,
            )
            // Personal flag
            .boolean(
                "is_personal",
                "true: only you see it; false: the team does. On an update, omit to leave it as it is",
                false,
            )
            .build()
    }
}

/// Thin alias over `MemoryTool` that pins a single `action` and
/// presents itself to MCP clients under a descriptive top-level
/// name. Lets opencode/Cursor/Codex/Claude Code (which render only
/// the tool name) show e.g. `contextstream_memory_update_doc`
/// instead of the generic `contextstream_memory`. All routing,
/// validation, and side effects still go through `MemoryTool`.
pub struct MemoryActionAlias {
    inner: Arc<MemoryTool>,
    metadata: ToolMetadata,
    schema: Value,
    action: &'static str,
}

impl MemoryActionAlias {
    pub fn new(
        inner: Arc<MemoryTool>,
        name: &'static str,
        title: &'static str,
        description: &'static str,
        action: &'static str,
        annotations: ToolAnnotations,
        schema: Value,
    ) -> Self {
        Self {
            inner,
            metadata: ToolMetadata {
                name: name.to_string(),
                title: title.to_string(),
                description: description.to_string(),
                category: ToolCategory::Memory,
                annotations,
                is_pro: false,
                required_tier: None,
            },
            schema,
            action,
        }
    }
}

fn memory_update_task_schema() -> Value {
    SchemaBuilder::new()
        .description(
            "Update an existing task in ContextStream memory. workspace_id is required; reuse the exact value returned by init/context.",
        )
        .uuid("task_id", "Task ID", true)
        .uuid(
            "workspace_id",
            "REQUIRED. Exact workspace ID returned by init/context for the task's workspace.",
            true,
        )
        .uuid(
            "project_id",
            "Project ID returned by init/context when project scope is available",
            false,
        )
        .string("title", "New title (optional)", false)
        .string("description", "New description (optional)", false)
        .string("priority", "Priority (low|medium|high|urgent)", false)
        .string_enum(
            "task_status",
            "New status",
            &[
                "pending",
                "in_progress",
                "completed",
                "blocked",
                "cancelled",
            ],
            false,
        )
        .string("blocked_reason", "Reason (when status=blocked)", false)
        .build()
}

#[async_trait]
impl ToolHandler for MemoryActionAlias {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let mut input = match input {
            Value::Object(map) => Value::Object(map),
            Value::Null => Value::Object(serde_json::Map::new()),
            other => {
                return Err(Error::Validation(format!(
                    "memory alias `{}` expects an object input, got {}",
                    self.action,
                    match &other {
                        Value::Array(_) => "array",
                        Value::String(_) => "string",
                        Value::Number(_) => "number",
                        Value::Bool(_) => "boolean",
                        _ => "unknown",
                    }
                )))
            }
        };
        if let Some(obj) = input.as_object_mut() {
            obj.insert("action".to_string(), Value::String(self.action.to_string()));
        }
        self.inner.execute(input).await
    }

    fn metadata(&self) -> &ToolMetadata {
        &self.metadata
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }
}

/// Register all memory tools.
pub fn register_memory_tools(
    registry: &mut crate::registry::ToolRegistry,
    client: ContextStreamClient,
    session: Arc<mcp_session::SessionManager>,
) {
    // Snapshot the legacy layer for compatibility routing.
    let atlas_layer = registry.atlas_layer().clone();
    let acceleration_layer = registry.acceleration_layer().clone();
    let memory = Arc::new(MemoryTool::with_acceleration(
        client.clone(),
        session.clone(),
        atlas_layer.clone(),
        acceleration_layer,
    ));
    registry.register("memory", memory.clone());
    registry.register(
        "memory_search",
        Arc::new(MemorySearchTool::new(client.clone())),
    );
    registry.register(
        "memory_create_node",
        Arc::new(CreateMemoryNodeTool::new(client.clone(), session.clone())),
    );
    registry.register(
        "memory_decisions",
        Arc::new(MemoryDecisionsTool::with_session_and_atlas(
            client.clone(),
            session,
            atlas_layer.clone(),
        )),
    );

    // Per-action aliases for the most common write operations. Each
    // shares the same `MemoryTool` and is rendered by clients with
    // its own self-describing name.
    registry.register(
        "memory_create_doc",
        Arc::new(MemoryActionAlias::new(
            memory.clone(),
            "memory_create_doc",
            "Save doc to ContextStream",
            "Save a new doc (runbook, ADR, RFC, postmortem, spec, etc.) to ContextStream memory. \
             Same as memory(action=\"create_doc\"). Use this when the user asks to save/create a \
             doc, runbook, ADR, RFC, postmortem, retro, release notes, playbook, PRD, design spec, \
             glossary entry, etc.",
            "create_doc",
            ToolAnnotations::write(),
            SchemaBuilder::new()
                .description("Save a new doc to ContextStream memory")
                .string("title", "Doc title", true)
                .string(
                    "content",
                    "Doc content (markdown), at most about 2 MB",
                    true,
                )
                .string_enum(
                    "doc_type",
                    "Doc type",
                    &[
                        "roadmap",
                        "spec",
                        "runbook",
                        "adr",
                        "rfc",
                        "postmortem",
                        "retro",
                        "release_notes",
                        "playbook",
                        "prd",
                        "user_story",
                        "persona",
                        "interview",
                        "design_spec",
                        "critique",
                        "glossary",
                        "oncall_schedule",
                        "slo",
                        "q_and_a",
                        "changelog",
                        "style_guide",
                        "general",
                    ],
                    false,
                )
                .uuid("workspace_id", "Workspace ID. Reuse current.", false)
                .uuid("project_id", "Project ID. Reuse current.", false)
                .boolean("is_personal", "Mark as personal", false)
                .build(),
        )),
    );
    registry.register(
        "memory_update_doc",
        Arc::new(MemoryActionAlias::new(
            memory.clone(),
            "memory_update_doc",
            "Update doc in ContextStream",
            "Update an existing doc in ContextStream memory. Same as \
             memory(action=\"update_doc\"). Use this when the user asks to update/edit a doc, \
             runbook, ADR, RFC, postmortem, retro, etc.",
            "update_doc",
            ToolAnnotations::destructive(),
            SchemaBuilder::new()
                .description("Update an existing doc in ContextStream memory")
                .string("doc_id", "Doc ID", true)
                .string("title", "New title (optional)", false)
                .string(
                    "content",
                    "New whole content (optional). To change part of a doc, use ops instead.",
                    false,
                )
                .property("ops", super::doc_ops::doc_ops_schema(), false)
                .string_enum(
                    "doc_type",
                    "New doc type (optional)",
                    &[
                        "roadmap",
                        "spec",
                        "runbook",
                        "adr",
                        "rfc",
                        "postmortem",
                        "retro",
                        "release_notes",
                        "playbook",
                        "prd",
                        "user_story",
                        "persona",
                        "interview",
                        "design_spec",
                        "critique",
                        "glossary",
                        "oncall_schedule",
                        "slo",
                        "q_and_a",
                        "changelog",
                        "style_guide",
                        "general",
                    ],
                    false,
                )
                .boolean(
                    "is_personal",
                    "Change visibility: true for personal, false for team-visible (omit to leave unchanged)",
                    false,
                )
                .build(),
        )),
    );
    registry.register(
        "memory_delete_doc",
        Arc::new(MemoryActionAlias::new(
            memory.clone(),
            "memory_delete_doc",
            "Delete doc in ContextStream",
            "Delete a doc from ContextStream memory. Same as delete(action=\"memory.delete_doc\").",
            "delete_doc",
            ToolAnnotations::destructive(),
            SchemaBuilder::new()
                .description("Delete a doc from ContextStream memory")
                .string("doc_id", "Doc ID", true)
                .build(),
        )),
    );
    registry.register(
        "memory_create_task",
        Arc::new(MemoryActionAlias::new(
            memory.clone(),
            "memory_create_task",
            "Save task to ContextStream",
            "Save a tracked task to ContextStream memory. Same as memory(action=\"create_task\"). \
             Include `plan_id` + `plan_step_id` when the task belongs to a plan.",
            "create_task",
            ToolAnnotations::write(),
            SchemaBuilder::new()
                .description("Save a tracked task to ContextStream memory")
                .string("title", "Task title", true)
                .string(
                    "description",
                    "What to do and how it is verified (one to three sentences)",
                    false,
                )
                .uuid("plan_id", "Linked plan ID", false)
                .string("plan_step_id", "Linked plan step ID", false)
                .string("priority", "Priority (low|medium|high|urgent)", false)
                .string_enum(
                    "task_status",
                    "Initial status",
                    &[
                        "pending",
                        "in_progress",
                        "completed",
                        "blocked",
                        "cancelled",
                    ],
                    false,
                )
                .uuid(
                    "workspace_id",
                    "REQUIRED. Exact workspace ID returned by init/context.",
                    true,
                )
                .uuid("project_id", "Project ID. Reuse current.", false)
                .build(),
        )),
    );
    registry.register(
        "memory_update_task",
        Arc::new(MemoryActionAlias::new(
            memory.clone(),
            "memory_update_task",
            "Update task in ContextStream",
            "Update an existing task in ContextStream memory. Same as \
             memory(action=\"update_task\"). `workspace_id` is required; reuse the exact value \
             returned by init/context.",
            "update_task",
            ToolAnnotations::destructive(),
            memory_update_task_schema(),
        )),
    );
    registry.register(
        "memory_create_todo",
        Arc::new(MemoryActionAlias::new(
            memory.clone(),
            "memory_create_todo",
            "Save todo to ContextStream",
            "Save a personal/team todo to ContextStream memory. Same as \
             memory(action=\"create_todo\").",
            "create_todo",
            ToolAnnotations::write(),
            SchemaBuilder::new()
                .description("Save a todo to ContextStream memory")
                .string("title", "Todo title", true)
                .string("content", "Todo details (optional)", false)
                .string("todo_priority", "low|medium|high|urgent", false)
                .string(
                    "due_at",
                    "ISO 8601 with a time, e.g. 2027-01-05T17:00:00Z",
                    false,
                )
                .boolean("is_personal", "Mark as personal", false)
                .uuid("workspace_id", "Workspace ID. Reuse current.", false)
                .uuid("project_id", "Project ID. Reuse current.", false)
                .build(),
        )),
    );
    registry.register(
        "memory_complete_todo",
        Arc::new(MemoryActionAlias::new(
            memory.clone(),
            "memory_complete_todo",
            "Complete todo in ContextStream",
            "Mark a ContextStream todo as completed. Same as memory(action=\"complete_todo\").",
            "complete_todo",
            ToolAnnotations::write(),
            SchemaBuilder::new()
                .description("Complete a todo in ContextStream memory")
                .uuid("todo_id", "Todo ID", true)
                .build(),
        )),
    );
    registry.register(
        "memory_create_event",
        Arc::new(MemoryActionAlias::new(
            memory,
            "memory_create_event",
            "Save event to ContextStream",
            "Save a memory event (decision, insight, achievement, status_update, etc.) to \
             ContextStream. Same as memory(action=\"create_event\"). Prefer session-side tools \
             (session_capture, session_capture_lesson, capture_plan) when the event maps to one.",
            "create_event",
            ToolAnnotations::write(),
            SchemaBuilder::new()
                .description("Save a memory event to ContextStream")
                .string("title", "Event title", true)
                .string("content", "Event content", false)
                .string_enum(
                    "event_type",
                    "Event type",
                    &[
                        "decision",
                        "preference",
                        "insight",
                        "uncategorized",
                        "note",
                        "general",
                        "manual_note",
                        "implementation",
                        "operation",
                        "command_execution",
                        "file_operation",
                        "task",
                        "bug",
                        "feature",
                        "correction",
                        "lesson",
                        "warning",
                        "frustration",
                        "conversation",
                        "session_snapshot",
                        "standup",
                        "status_update",
                        "question",
                        "approval",
                        "feedback",
                        "discovery",
                        "achievement",
                    ],
                    false,
                )
                .uuid("workspace_id", "Workspace ID. Reuse current.", false)
                .uuid("project_id", "Project ID. Reuse current.", false)
                .build(),
        )),
    );
}

#[cfg(test)]
#[path = "memory_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "memory_excerpt_tests.rs"]
mod excerpt_tests;

#[cfg(test)]
#[path = "memory_record_tests.rs"]
mod record_tests;
