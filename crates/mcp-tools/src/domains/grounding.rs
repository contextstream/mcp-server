//! Auto-grounding: parse `session_recall` payloads and render `[GROUNDING]` blocks.

use crate::domains::display_title::{
    extract_display_date, extract_display_title, extract_search_keywords, is_placeholder_title,
    normalize_recall_payload,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::time::Duration;
use uuid::Uuid;

#[path = "grounding_rollout.rs"]
pub mod rollout;

/// One ranked prior-work hit for display in `context()`.
#[derive(Debug, Clone, Serialize)]
pub struct GroundingHit {
    pub kind: String,
    pub title: String,
    pub score: f64,
    /// Evidence is separate from legacy ordinal scores. Missing means unknown,
    /// not calibrated confidence (including responses from older servers).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retrieval_provenance: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_project_id: Option<String>,
    /// UUID or natural key for follow-up tool calls.
    pub id_hint: Option<String>,
    /// Source field used for `id_hint`, when known.
    pub id_field: Option<String>,
    /// Optional ISO date for compact display.
    pub date: Option<String>,
    /// Best timestamp found on the source item, used for freshness checks.
    pub source_timestamp: Option<DateTime<Utc>>,
    /// Age in whole days at parse time when a source timestamp exists.
    pub age_days: Option<i64>,
    /// Whether this hit is time-sensitive and older than the local freshness window,
    /// or has been superseded by a newer item.
    pub stale: bool,
    /// Why the hit is stale: `superseded` (a `superseded_by` link or
    /// `status=superseded`), `historical_status`, or `aged`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
    /// Whether this hit is a prior snapshot/status claim about unfinished or failed work.
    /// These are useful evidence, but must never be treated as current truth without refresh.
    pub historical_status_claim: bool,
    /// Keywords for search/recall tool hints when title is generic.
    pub search_keywords: String,
    /// Rendered note when the API flagged this decision as overlapping
    /// another session's decision on the same subject (`possible_conflicts`).
    pub conflict_note: Option<String>,
    /// Shared knowledge: the linked workspace this hit came from, when it
    /// came from one (read-only here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace: Option<String>,
}

/// Missing evidence and unavailable retrieval are intentionally different.
/// Selection is evaluated after immutable recall-cache lookup; session state
/// never contaminates another session's cached evidence bundle.
#[derive(Debug, Clone, Serialize)]
pub struct GroundingRecall {
    pub hits: Vec<GroundingHit>,
    pub status: String,
    pub selection_mode: &'static str,
    pub shadow_hit_count: usize,
    pub legacy_hit_count: usize,
    pub overlap_count: usize,
}

impl GroundingRecall {
    pub fn unavailable() -> Self {
        Self::empty("unavailable")
    }
    pub fn disabled() -> Self {
        Self::empty("disabled")
    }
    fn empty(status: &str) -> Self {
        Self {
            hits: vec![],
            status: status.to_string(),
            selection_mode: "shadow",
            shadow_hit_count: 0,
            legacy_hit_count: 0,
            overlap_count: 0,
        }
    }
}

pub fn recall_with_shadow(recall: Value, session_id: Option<&str>) -> GroundingRecall {
    recall_with_mode(recall, session_id, "shadow")
}

pub fn recall_with_rollout(
    recall: Value,
    session_id: Option<&str>,
    subject: Option<&str>,
    workspace: Option<&str>,
    project: Option<&str>,
) -> GroundingRecall {
    // A custom presentation threshold/cap has not passed the frozen evaluator.
    let mode = if grounding_max_hits() == 5 && grounding_min_score() == 0.4 {
        rollout::serving_mode(subject, workspace, project)
    } else {
        "shadow"
    };
    recall_with_mode(recall, session_id, mode)
}

/// Offline evaluator uses the exact runtime selector, not a reimplementation.
/// This does not change the process-wide serving configuration.
pub fn replay_selection(
    recall: Value,
    session_id: Option<&str>,
    candidate: bool,
) -> GroundingRecall {
    recall_with_mode(
        recall,
        session_id,
        if candidate { "evaluation" } else { "shadow" },
    )
}

/// Candidate serving must not leak rejected supplements through the structured
/// half of a response after its text has already used the qualified selector.
pub fn retain_selected_payload(recall: &mut Value, hits: &[GroundingHit]) {
    remove_superseded_core_projections(recall);
    // Linked docs are never candidate evidence (their scope is another workspace), so the
    // candidate text leaves them out, and so does the structured half.
    if let Some(object) = recall.as_object_mut() {
        object.remove("supplemental_linked_results");
    }
    let query = CandidateQueryEvidence::from_payload(recall);
    let mut seen = std::collections::HashSet::new();
    for field in ["results", "supplemental_results"] {
        if let Some(items) = recall.get_mut(field).and_then(Value::as_array_mut) {
            items.retain(|item| {
                let (id, id_field) = id_hint(item);
                let project = retrieval_provenance(item)
                    .and_then(|p| p.get("source_scope"))
                    .and_then(|s| s.get("project_id"))
                    .and_then(Value::as_str);
                id.is_some()
                    && candidate_evidence_admits(retrieval_provenance(item), query.as_ref())
                    && hits.iter().any(|hit| {
                        hit.id_hint == id
                            && hit.id_field == id_field
                            && hit.source_project_id.as_deref() == project
                            && hit.retrieval_provenance.as_ref() == retrieval_provenance(item)
                            && hit.title == extract_display_title(item)
                    })
                    && seen.insert((source_identity_kind(item), id, project.map(str::to_owned)))
            });
        }
    }
}

fn remove_superseded_core_projections(recall: &mut Value) {
    // A freshly authorized source (including a revoked/deleted source omitted
    // by the authority) replaces its older core-cache projection BEFORE
    // admission. Otherwise stale matching bytes could defeat a fresh miss.
    let sources = recall
        .get("supplemental_source_ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(results) = recall.get_mut("results").and_then(Value::as_array_mut) {
        results.retain(|item| {
            !sources.iter().any(|source| {
                source["kind"].as_str() == Some(source_identity_kind(item).as_str())
                    && source["id"].as_str()
                        == metadata_str(item, "source_entity_id")
                            .or_else(|| metadata_str(item, "id"))
                            .as_deref()
            })
        });
    }
}

fn recall_with_mode(
    mut recall: Value,
    session_id: Option<&str>,
    mode: &'static str,
) -> GroundingRecall {
    let started = std::time::Instant::now();
    normalize_recall_payload(&mut recall);
    if !recall.get("results").is_some_and(Value::is_array) {
        return GroundingRecall::unavailable();
    }
    if mode != "shadow"
        && recall.get("supplemental_status").and_then(Value::as_str) == Some("unavailable")
    {
        let mut unavailable = GroundingRecall::unavailable();
        unavailable.selection_mode = mode;
        return unavailable;
    }
    let hits = parse_recall_results(&recall);
    let query_evidence = CandidateQueryEvidence::from_payload(&recall);
    // Work on a private copy. Current-session evidence can break ties only
    // after the candidate proves query relevance. No active directives are
    // synthesized from recalled approvals or old permission requests.
    let mut shadow_payload = recall.clone();
    remove_superseded_core_projections(&mut shadow_payload);
    // Only the dedicated primary-authority endpoint populates this field.
    // Raw doc_matches/decision_matches remain legacy output, never evidence.
    let supplemental = shadow_payload
        .get("supplemental_results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(results) = shadow_payload
        .get_mut("results")
        .and_then(Value::as_array_mut)
    {
        results.extend(supplemental);
        let mut seen = std::collections::HashSet::new();
        results.retain(|item| {
            // An irrelevant projection must not consume the canonical identity
            // before a later projection proves query relevance.
            if !candidate_evidence_admits(retrieval_provenance(item), query_evidence.as_ref()) {
                return false;
            }
            let identity =
                metadata_str(item, "source_entity_id").or_else(|| metadata_str(item, "id"));
            identity
                .map(|id| {
                    seen.insert((
                        query_evidence
                            .as_ref()
                            .and_then(|query| query.source_project(retrieval_provenance(item)?)),
                        source_identity_kind(item),
                        id,
                    ))
                })
                .unwrap_or(true)
        });
        // Cross-source ordinal scores are not calibrated. Use the same final
        // display evidence for all sources; stable sort retains discovery order
        // on equal coverage, with current-session identity only a tie-breaker.
        results.sort_by(|a, b| {
            let coverage = |item: &Value| {
                retrieval_provenance(item)
                    .and_then(|e| e.get("lexical_query_coverage"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
            };
            coverage(b)
                .partial_cmp(&coverage(a))
                .unwrap_or(Ordering::Equal)
                .then_with(|| {
                    if let Some(session) = session_id.filter(|s| !s.is_empty()) {
                        (metadata_str(a, "session_id").as_deref() != Some(session))
                            .cmp(&(metadata_str(b, "session_id").as_deref() != Some(session)))
                    } else {
                        Ordering::Equal
                    }
                })
        });
    }
    let shadow = parse_recall_results_with_policy(&shadow_payload, true);
    let legacy_hit_count = hits.len();
    let overlap_count = shadow
        .iter()
        .filter(|candidate| {
            candidate.id_hint.is_some()
                && hits.iter().any(|legacy| {
                    legacy.id_hint == candidate.id_hint
                        && legacy.id_field == candidate.id_field
                        && legacy.source_project_id == candidate.source_project_id
                })
        })
        .count();
    let shadow_hit_count = shadow.len();
    let hits = if mode == "shadow" { hits } else { shadow };
    // Only closed labels and counts leave the selection layer as telemetry.
    // No query, title, subject, project, source id or recalled content is logged.
    tracing::debug!(
        policy_revision = rollout::POLICY_REVISION,
        selection_mode = mode,
        legacy_hit_count,
        candidate_hit_count = shadow_hit_count,
        overlap_count,
        elapsed_us = started.elapsed().as_micros() as u64,
        "grounding selection"
    );
    GroundingRecall {
        status: if hits.is_empty() {
            "no_evidence"
        } else {
            "available"
        }
        .to_string(),
        shadow_hit_count,
        legacy_hit_count,
        overlap_count,
        hits,
        selection_mode: mode,
    }
}

impl GroundingRecall {
    pub fn telemetry(&self) -> Value {
        serde_json::json!({"status":self.status,"selection_mode":self.selection_mode,
            "policy_revision":rollout::POLICY_REVISION,"shadow_hit_count":self.shadow_hit_count,
            "legacy_hit_count":self.legacy_hit_count,"overlap_count":self.overlap_count})
    }
}

/// Appended to a compact decisions block when any entry carries a conflict flag.
pub const DECISION_CONFLICT_RULE_COMPACT: &str = "\n  [DECISION_CONFLICT] A ⚠️ decision above overlaps another session's decision on the same subject. Do not pick one silently: confirm with the user which stands, then supersede the other (memory(action=\"decisions\") decision actions).";
/// Verbose form of [`DECISION_CONFLICT_RULE_COMPACT`].
pub const DECISION_CONFLICT_RULE_VERBOSE: &str = "⚠️ [DECISION_CONFLICT] A decision above overlaps another session's decision on the same subject. Do not pick one silently: confirm with the user which stands, then supersede the other via memory(action=\"decisions\") decision actions.\n";

/// Said on a decision capture the API answered before its conflict check
/// finished (`possible_conflicts_status: "deferred"`): the check goes on and
/// attaches any overlapping decision to this one afterwards.
pub const DECISION_CONFLICT_CHECK_PENDING: &str = "[CONFLICT_CHECK_PENDING] The decision is saved, but the check for overlapping decisions was still running when it was answered; any conflict is attached to this decision within a few seconds. Before relying on it, look at it again with memory(action=\"decisions\").";

/// Said on a decision capture whose conflict check could not run
/// (`possible_conflicts_status: "unavailable"`): nobody has looked for an
/// overlapping decision.
pub const DECISION_CONFLICT_CHECK_UNAVAILABLE: &str = "[CONFLICT_CHECK_UNAVAILABLE] The decision is saved, but the check for overlapping decisions could not run. Look for an earlier decision on the same subject with memory(action=\"decisions\", query=...) before relying on this one.";

/// The API's `possible_conflicts_status` on a decision capture response,
/// read from the top level, `metadata`, or under `data` / `decision`.
pub fn decision_conflict_check_status(value: &Value) -> Option<&str> {
    fn status(v: &Value) -> Option<&str> {
        v.get("possible_conflicts_status")
            .or_else(|| {
                v.get("metadata")
                    .and_then(|m| m.get("possible_conflicts_status"))
            })
            .and_then(Value::as_str)
    }
    [
        Some(value),
        value.get("data"),
        value.get("decision"),
        value.get("data").and_then(|d| d.get("decision")),
    ]
    .into_iter()
    .flatten()
    .find_map(status)
}

/// Whether the API answered a decision capture before its conflict check
/// finished (`possible_conflicts_status: "deferred"`).
pub fn decision_conflict_check_pending(value: &Value) -> bool {
    decision_conflict_check_status(value) == Some("deferred")
}

/// The agent-facing line for a capture whose conflict check is still
/// running or could not run; `None` when it ran (or the API predates it).
pub fn decision_conflict_check_notice(value: &Value) -> Option<(&'static str, &'static str)> {
    match decision_conflict_check_status(value) {
        Some("deferred") => Some(("pending", DECISION_CONFLICT_CHECK_PENDING)),
        Some("unavailable") => Some(("unavailable", DECISION_CONFLICT_CHECK_UNAVAILABLE)),
        _ => None,
    }
}

/// Render the API's `possible_conflicts` flag on a decision-shaped value
/// (a recent-decision preview, a capture response, or a recall hit whose
/// `metadata` carries the flag). `None` when there is nothing to warn about.
pub fn decision_conflict_note(value: &Value) -> Option<String> {
    let entries = value
        .get("possible_conflicts")
        .or_else(|| {
            value
                .get("metadata")
                .and_then(|m| m.get("possible_conflicts"))
        })
        .and_then(Value::as_array)?;
    let notes: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            let summary = entry.get("summary").and_then(Value::as_str)?.trim();
            if summary.is_empty() {
                return None;
            }
            let relation = entry
                .get("relation")
                .and_then(Value::as_str)
                .filter(|r| !r.trim().is_empty())
                .unwrap_or("earlier");
            let mut qualifiers = vec![relation.to_string()];
            if let Some(age) = entry
                .get("captured_at")
                .and_then(Value::as_str)
                .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                .map(|ts| age_days(ts.with_timezone(&Utc)))
            {
                qualifiers.push(match age {
                    0 => "today".to_string(),
                    1 => "1d old".to_string(),
                    n => format!("{n}d old"),
                });
            }
            Some(format!(
                "\"{}\" ({})",
                summary.chars().take(100).collect::<String>(),
                qualifiers.join(", ")
            ))
        })
        .collect();
    if notes.is_empty() {
        return None;
    }
    let shown = notes.iter().take(2).cloned().collect::<Vec<_>>().join("; ");
    let extra = notes.len().saturating_sub(2);
    Some(if extra > 0 {
        format!("⚠️ possible conflict with {shown} (+{extra} more) from another session")
    } else {
        format!("⚠️ possible conflict with {shown} from another session")
    })
}

pub fn grounding_enabled() -> bool {
    !matches!(
        std::env::var("CONTEXTSTREAM_GROUNDING_ENABLED")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

pub fn grounding_min_score() -> f64 {
    std::env::var("CONTEXTSTREAM_GROUNDING_MIN_SCORE")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0.4)
}

pub fn grounding_max_hits() -> usize {
    std::env::var("CONTEXTSTREAM_GROUNDING_MAX_HITS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(5)
        .clamp(1, 12)
}

pub fn grounding_timeout() -> Duration {
    let ms: u64 = std::env::var("CONTEXTSTREAM_GROUNDING_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(3000);
    Duration::from_millis(ms.clamp(500, 10_000))
}

fn item_score(item: &Value) -> f64 {
    item.get("score")
        .and_then(|v| v.as_f64())
        .or_else(|| item.get("similarity").and_then(|v| v.as_f64()))
        .or_else(|| item.get("relevance").and_then(|v| v.as_f64()))
        .unwrap_or(0.0)
}

fn metadata_str(item: &Value, field: &str) -> Option<String> {
    item.get(field)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            item.get("metadata")
                .and_then(|m| m.get(field))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

fn original_type(item: &Value) -> Option<String> {
    metadata_str(item, "original_type").map(|s| s.to_ascii_lowercase())
}

fn event_type(item: &Value) -> Option<String> {
    metadata_str(item, "event_type").map(|s| s.to_ascii_lowercase())
}

/// A hit whose source carries a `superseded_by` link (or `status=superseded`)
/// is stale regardless of age: a newer decision/lesson replaced it.
fn is_superseded(item: &Value) -> bool {
    if metadata_str(item, "superseded_by").is_some() {
        return true;
    }
    metadata_str(item, "status")
        .map(|status| status.eq_ignore_ascii_case("superseded"))
        .unwrap_or(false)
}

fn metadata_time(item: &Value) -> Option<DateTime<Utc>> {
    for field in [
        "occurred_at",
        "captured_at",
        "updated_at",
        "created_at",
        "timestamp",
    ] {
        if let Some(raw) = metadata_str(item, field) {
            if let Ok(ts) = DateTime::parse_from_rfc3339(&raw) {
                return Some(ts.with_timezone(&Utc));
            }
            if let Ok(date) = chrono::NaiveDate::parse_from_str(&raw, "%Y-%m-%d") {
                if let Some(naive) = date.and_hms_opt(0, 0, 0) {
                    return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
                }
            }
        }
    }
    None
}

/// Operational/telemetry kinds that must prove freshness to ground anything.
/// Current servers exclude hook-sourced telemetry at the recall surface;
/// this renderer guard covers older servers and cached payloads.
fn is_operational_noise_kind(kind_or_type: &str) -> bool {
    matches!(
        kind_or_type,
        "operation" | "command_execution" | "file_operation" | "permission_request"
    ) || kind_or_type.contains("command execution")
        || kind_or_type.contains("file operation")
}

/// Freshness window for operational kinds in `[GROUNDING]` (days). A
/// permission prompt or subagent lifecycle event from months ago is never
/// "prior work for this message"; unknown age counts as stale.
const OPERATIONAL_KIND_MAX_AGE_DAYS: i64 = 7;

fn is_time_sensitive_kind(kind: &str) -> bool {
    kind.contains("decision")
        || kind.contains("transcript")
        || kind.contains("conversation")
        || kind.contains("session")
        || kind.contains("snapshot")
        || kind.contains("plan")
        || kind.contains("task")
}

fn is_snapshot_like_kind(kind: &str) -> bool {
    kind.contains("snapshot") || kind == "session_snapshot"
}

pub(crate) fn looks_like_historical_status_claim(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    [
        "unexecuted",
        "unrun",
        "unanswered",
        "no response",
        "no output",
        "zero output",
        "empty placeholder",
        "produced no response",
        "produced no output",
        "produced the empty placeholder",
        "assistant produced no response",
        "assistant produced no output",
        "checklist was not executed",
        "not executed",
        "not run",
        "remains fully unexecuted",
        "remains unanswered",
        "remains unrun",
        "remains incomplete",
        "remains pending",
        "status ping unanswered",
        "silent failure",
    ]
    .iter()
    .any(|phrase| value.contains(phrase))
}

fn append_status_text_field(out: &mut String, item: &Value, field: &str) {
    if let Some(value) = metadata_str(item, field) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&value);
    }
}

fn status_claim_text(item: &Value, title: &str, search_keywords: &str) -> String {
    let mut out = String::new();
    if !title.trim().is_empty() {
        out.push_str(title);
    }
    if !search_keywords.trim().is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(search_keywords);
    }
    for field in [
        "content",
        "content_preview",
        "summary",
        "description",
        "body",
        "text",
        "value",
        "preview",
    ] {
        append_status_text_field(&mut out, item, field);
    }
    out
}

fn stale_after_days(kind: &str) -> Option<i64> {
    if !is_time_sensitive_kind(kind) {
        return None;
    }
    let default_days = if kind.contains("plan") || kind.contains("task") {
        30
    } else {
        14
    };
    Some(
        std::env::var("CONTEXTSTREAM_GROUNDING_STALE_DAYS")
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(default_days)
            .clamp(1, 3650),
    )
}

fn age_days(timestamp: DateTime<Utc>) -> i64 {
    Utc::now()
        .signed_duration_since(timestamp)
        .num_days()
        .max(0)
}

/// Context Feed items carry `feed_id` plus a feed name/item id; they are
/// surfaced through the `feed` tool rather than memory lookups.
fn is_feed_item(item: &Value) -> bool {
    item.get("feed_id").and_then(Value::as_str).is_some()
        && (item.get("feed_name").is_some()
            || item.get("item_id").is_some()
            || item.get("item_kind").is_some())
}

fn classify_kind(item: &Value) -> String {
    if is_feed_item(item) {
        return "feed_item".to_string();
    }
    if let Some(ot) = original_type(item) {
        return ot;
    }
    if let Some(et) = event_type(item) {
        return et;
    }
    // Knowledge nodes keep their type (preference, constraint, fact, …)
    // under metadata.node_type; the result type labelled them all
    // "knowledgenode", so a constraint read like any search hit (#414).
    if let Some(node_type) = metadata_str(item, "node_type") {
        return node_type.to_ascii_lowercase();
    }
    item.get("kind")
        .or_else(|| item.get("type"))
        .or_else(|| item.get("source_type"))
        .or_else(|| item.get("result_type"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "hit".to_string())
}

fn source_identity_kind(item: &Value) -> String {
    if let Some(kind) = metadata_str(item, "source_kind") {
        return kind;
    }
    if metadata_str(item, "transcript_id").is_some() {
        return "transcript".into();
    }
    if metadata_str(item, "doc_id").is_some() {
        return "doc".into();
    }
    if metadata_str(item, "node_id").is_some() {
        return "node".into();
    }
    match item
        .get("result_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "knowledge_node" | "knowledgenode" | "node" => "node".into(),
        "doc" | "document" => "doc".into(),
        _ => "event".into(),
    }
}

#[test]
fn supplemental_evidence_enters_candidate_only_and_keeps_typed_ids() {
    let mut payload = scoped_test_payload(serde_json::json!({"results":[
        {"id":"same","result_type":"event","score":0.99,"metadata":{"event_id":"same","title":"Routing","retrieval_provenance":{"query_term_matches":1}}},
        {"id":"same","result_type":"doc","score":0.0,"metadata":{"doc_id":"same","title":"Routing history","retrieval_provenance":{"query_term_matches":2}}},
        {"id":"same","result_type":"knowledge_node","score":0.0,"metadata":{"node_id":"same","summary":"Routing history","retrieval_provenance":{"query_term_matches":2}}}
    ]}));
    let supplements = payload["results"].as_array_mut().unwrap().split_off(1);
    payload["supplemental_results"] = serde_json::json!(supplements);
    let legacy = replay_selection(payload.clone(), None, false);
    assert_eq!(legacy.hits.len(), 1);
    let candidate = replay_selection(payload.clone(), None, true);
    assert_eq!(candidate.hits.len(), 3);
    assert_eq!(candidate.hits[0].id_field.as_deref(), Some("doc_id"));
    assert_eq!(candidate.hits[1].id_field.as_deref(), Some("node_id"));
    let text = format_grounding_block(&candidate.hits, true);
    assert!(text.contains("get_doc"));
    assert!(text.contains("get_node"));
    payload["supplemental_results"][0]["metadata"]["retrieval_provenance"] = Value::Null;
    let candidate = replay_selection(payload.clone(), None, true);
    assert_eq!(candidate.hits.len(), 2);
    let mut display = payload.clone();
    retain_selected_payload(&mut display, &candidate.hits);
    assert_eq!(display["supplemental_results"].as_array().unwrap().len(), 1);
    assert_eq!(
        display["supplemental_results"][0]["metadata"]["node_id"],
        "same"
    );
    payload["supplemental_status"] = serde_json::json!("unavailable");
    assert_eq!(replay_selection(payload, None, true).status, "unavailable");
}

#[test]
fn fresh_authority_replaces_stale_core_even_when_it_revokes_or_removes_relevance() {
    let mut payload = scoped_test_payload(serde_json::json!({"results":[{
        "id":"same","result_type":"event","score":0.99,
        "metadata":{"event_id":"same","title":"Stale matching bytes","retrieval_provenance":{"query_term_matches":2}}
    }]}));
    payload["supplemental_source_ids"] = serde_json::json!([{"kind":"event","id":"same"}]);
    payload["supplemental_results"] = serde_json::json!([]);
    assert_eq!(replay_selection(payload.clone(), None, false).hits.len(), 1);
    assert!(replay_selection(payload.clone(), None, true)
        .hits
        .is_empty());
    let mut fresh = payload["results"][0].clone();
    fresh["metadata"]["title"] = serde_json::json!("Fresh primary bytes");
    payload["supplemental_results"] = serde_json::json!([fresh]);
    let selected = replay_selection(payload.clone(), None, true);
    assert_eq!(selected.hits.len(), 1);
    assert_eq!(selected.hits[0].title, "Fresh primary bytes");
    let mut displayed = payload.clone();
    retain_selected_payload(&mut displayed, &selected.hits);
    assert!(displayed["results"].as_array().unwrap().is_empty());
    assert_eq!(
        displayed["supplemental_results"].as_array().unwrap().len(),
        1
    );
    payload["supplemental_results"][0]["metadata"]["retrieval_provenance"]["query_term_matches"] =
        serde_json::json!(0);
    payload["supplemental_results"][0]["metadata"]["retrieval_provenance"]
        ["lexical_query_coverage"] = serde_json::json!(0.0);
    assert!(replay_selection(payload, None, true).hits.is_empty());
}

fn id_hint(item: &Value) -> (Option<String>, Option<String>) {
    for key in [
        "transcript_id",
        "session_transcript_id",
        "event_id",
        "memory_event_id",
        "doc_id",
        "node_id",
        "feed_id",
        "id",
    ] {
        if let Some(v) = metadata_str(item, key) {
            return (Some(v), Some(key.to_string()));
        }
        if let Some(v) = item.get(key).and_then(|x| x.as_i64()) {
            return (Some(v.to_string()), Some(key.to_string()));
        }
    }
    (None, None)
}

/// Extract ranked hits from a `/session/recall` JSON body.
pub fn parse_recall_results(recall: &Value) -> Vec<GroundingHit> {
    parse_recall_results_with_policy(recall, false)
}

fn retrieval_provenance(item: &Value) -> Option<&Value> {
    item.get("retrieval_provenance").or_else(|| {
        item.get("metadata")
            .and_then(|m| m.get("retrieval_provenance"))
    })
}

struct CandidateQueryEvidence {
    query_sha256: String,
    workspace_id: Uuid,
    project_id: Option<Uuid>,
}

fn explicit_project(value: &Value) -> Option<Option<Uuid>> {
    if value.is_null() {
        Some(None)
    } else {
        Uuid::parse_str(value.as_str()?).ok().map(Some)
    }
}

impl CandidateQueryEvidence {
    fn from_payload(recall: &Value) -> Option<Self> {
        let query = recall.get("query")?.as_str()?;
        if query.trim().is_empty() {
            return None;
        }
        Some(Self {
            query_sha256: hex::encode(Sha256::digest(query.as_bytes())),
            workspace_id: Uuid::parse_str(recall.get("workspace_id")?.as_str()?).ok()?,
            project_id: explicit_project(recall.get("project_id")?)?,
        })
    }

    // None is unknown/invalid; Some(None) is a verified workspace source.
    fn source_project(&self, provenance: &Value) -> Option<Option<Uuid>> {
        let scope = provenance.get("source_scope")?;
        if Uuid::parse_str(scope.get("workspace_id")?.as_str()?).ok()? != self.workspace_id {
            return None;
        }
        let source = explicit_project(scope.get("project_id")?)?;
        if self
            .project_id
            .zip(source)
            .is_some_and(|(requested, actual)| requested != actual)
        {
            return None;
        }
        Some(source)
    }
}

fn candidate_evidence_admits(
    provenance: Option<&Value>,
    query: Option<&CandidateQueryEvidence>,
) -> bool {
    let (Some(p), Some(query)) = (provenance, query) else {
        return false;
    };
    let (Some(matches), Some(count), Some(coverage)) = (
        p.get("query_term_matches").and_then(Value::as_u64),
        p.get("query_term_count").and_then(Value::as_u64),
        p.get("lexical_query_coverage").and_then(Value::as_f64),
    ) else {
        return false;
    };
    p.get("version").and_then(Value::as_u64) == Some(2)
        && p.get("evidence_source").and_then(Value::as_str) == Some("primary_authorized_display")
        && p.get("score_kind").and_then(Value::as_str) == Some("uncalibrated")
        && p.get("calibration").and_then(Value::as_str) == Some("uncalibrated")
        && p.get("query_sha256").and_then(Value::as_str) == Some(query.query_sha256.as_str())
        && query.source_project(p).is_some()
        && count > 0
        && matches > 0
        && matches <= count
        && coverage.is_finite()
        && (0.4..=1.0).contains(&coverage)
        && (coverage - matches as f64 / count as f64).abs() <= 1e-9
}

/// Candidate admission policy is shadow-only until held-out qualification.
/// Rank positions never count as relevance in the candidate policy. The
/// legacy selector is retained for rollout comparison, not called confidence.
pub fn parse_recall_results_with_policy(
    recall: &Value,
    enforce_evidence: bool,
) -> Vec<GroundingHit> {
    let Some(results) = recall.get("results").and_then(|r| r.as_array()) else {
        return Vec::new();
    };

    let min = grounding_min_score();
    let query_evidence = CandidateQueryEvidence::from_payload(recall);
    let mut hits: Vec<GroundingHit> = results
        .iter()
        .filter_map(|item| {
            let score = item_score(item);
            let provenance = retrieval_provenance(item).cloned();
            let admitted = if enforce_evidence {
                // Coverage is observable lexical evidence, not a probability.
                // Similarity is deliberately not thresholded without calibration.
                candidate_evidence_admits(provenance.as_ref(), query_evidence.as_ref())
            } else {
                score.is_finite() && score >= min
            };
            if !admitted {
                return None;
            }
            let (id_hint, id_field) = id_hint(item);
            let kind = classify_kind(item);
            let title = extract_display_title(item);
            let search_keywords = extract_search_keywords(item);
            let historical_status_claim = is_snapshot_like_kind(&kind)
                && looks_like_historical_status_claim(&status_claim_text(
                    item,
                    &title,
                    &search_keywords,
                ));
            let source_timestamp = metadata_time(item);
            let age_days = source_timestamp.map(age_days);
            let operational_noise = std::iter::once(kind.clone())
                .chain(event_type(item))
                .chain(original_type(item))
                .any(|value| is_operational_noise_kind(&value));
            if operational_noise
                && age_days
                    .map(|age| age > OPERATIONAL_KIND_MAX_AGE_DAYS)
                    .unwrap_or(true)
            {
                return None;
            }
            let aged_stale = age_days
                .zip(stale_after_days(&kind))
                .map(|(age, limit)| age > limit)
                .unwrap_or(false);
            let superseded = is_superseded(item);
            let stale = historical_status_claim || aged_stale || superseded;
            let stale_reason = if superseded {
                Some("superseded".to_string())
            } else if historical_status_claim {
                Some("historical_status".to_string())
            } else if aged_stale {
                Some("aged".to_string())
            } else {
                None
            };
            let conflict_note = decision_conflict_note(item);
            Some(GroundingHit {
                kind,
                title,
                score,
                retrieval_provenance: provenance,
                source_project_id: if enforce_evidence {
                    query_evidence
                        .as_ref()?
                        .source_project(retrieval_provenance(item)?)?
                        .map(|id| id.to_string())
                } else {
                    metadata_str(item, "source_project_id")
                        .or_else(|| metadata_str(item, "project_id"))
                },
                search_keywords,
                id_hint,
                id_field,
                date: extract_display_date(item),
                source_timestamp,
                age_days,
                stale,
                stale_reason,
                historical_status_claim,
                conflict_note,
                source_workspace: super::linked_workspaces::linked_workspace_name(item)
                    .map(str::to_string),
            })
        })
        .collect();

    if !enforce_evidence {
        hits.sort_by(|a, b| {
            a.historical_status_claim
                .cmp(&b.historical_status_claim)
                .then_with(|| a.stale.cmp(&b.stale))
                .then_with(|| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal))
        });
    }
    hits.truncate(grounding_max_hits());
    hits
}

fn append_label_part(prefix: &mut String, part: &str) {
    if !prefix.is_empty() {
        prefix.push_str(" · ");
    }
    prefix.push_str(part);
}

fn format_hit_label(hit: &GroundingHit) -> String {
    let mut prefix = String::new();
    if !hit.kind.is_empty() && hit.kind != "hit" {
        prefix.push_str(&hit.kind.replace('_', " "));
    }
    if let Some(workspace) = hit.source_workspace.as_deref() {
        append_label_part(&mut prefix, &format!("from {workspace}"));
    }
    if let Some(age) = hit.age_days {
        if age == 0 {
            append_label_part(&mut prefix, "today");
        } else if age == 1 {
            append_label_part(&mut prefix, "1d old");
        } else {
            append_label_part(&mut prefix, &format!("{age}d old"));
        }
    } else if let Some(ref date) = hit.date {
        append_label_part(&mut prefix, date);
    }
    if hit.stale {
        append_label_part(&mut prefix, "stale-check");
    }
    if hit.stale_reason.as_deref() == Some("superseded") {
        append_label_part(&mut prefix, "superseded");
    }
    if hit.historical_status_claim {
        append_label_part(&mut prefix, "historical-status");
    }
    if hit.conflict_note.is_some() {
        append_label_part(&mut prefix, "conflict-check");
    }
    if prefix.is_empty() {
        hit.title.chars().take(120).collect()
    } else {
        format!(
            "[{}] {}",
            prefix,
            hit.title.chars().take(100).collect::<String>()
        )
    }
}

fn format_score_label(hit: &GroundingHit) -> String {
    if let Some(provenance) = &hit.retrieval_provenance {
        if provenance.get("score_kind").and_then(Value::as_str) == Some("rank_decay") {
            return match provenance.get("rank").and_then(Value::as_u64) {
                Some(rank) => format!("rank {rank}; relevance uncalibrated"),
                None => "ranked; relevance uncalibrated".to_string(),
            };
        }
    }
    format!("score {:.2}; relevance uncalibrated", hit.score)
}

fn recall_hint_keywords(hit: &GroundingHit, item_keywords: &str) -> String {
    if is_placeholder_title(&hit.title) || hit.title.starts_with("Memory ") {
        item_keywords.replace('"', "'")
    } else {
        hit.title.replace('"', "'")
    }
}

fn action_hint(hit: &GroundingHit, search_keywords: &str) -> String {
    let k = hit.kind.as_str();
    let id = hit.id_hint.as_deref().unwrap_or("");
    let id_field = hit.id_field.as_deref().unwrap_or("");
    let q = recall_hint_keywords(hit, search_keywords);

    if k == "feed_item" || k.starts_with("feed_") {
        if id_field == "feed_id" && !id.is_empty() {
            return format!("feed(action=\"items\", feed_id=\"{id}\")");
        }
        return format!("feed(action=\"ground\", query=\"{q}\")");
    }
    if is_transcript_id_field(id_field) && !id.is_empty() {
        return format!("memory(action=\"get_transcript\", transcript_id=\"{id}\")");
    }
    if is_doc_id_field(id_field) && !id.is_empty() {
        return format!("memory(action=\"get_doc\", doc_id=\"{id}\")");
    }
    if id_field == "node_id" && !id.is_empty() {
        return format!("memory(action=\"get_node\", node_id=\"{id}\")");
    }

    if (k.contains("transcript") || k.contains("conversation") || k == "session")
        && !is_event_id_field(id_field)
    {
        if !id.is_empty() {
            return format!("memory(action=\"get_transcript\", transcript_id=\"{id}\")");
        }
        return format!("memory(action=\"search_transcripts\", query=\"{q}\")");
    }
    if k.contains("snapshot") || k.contains("session_snapshot") {
        if !id.is_empty() {
            return format!("memory(action=\"get_event\", event_id=\"{id}\")");
        }
        return "memory(action=\"list_events\", event_type=\"session_snapshot\")".to_string();
    }
    if k.contains("decision") {
        return format!("memory(action=\"decisions\", query=\"{q}\")");
    }
    if k.contains("lesson") {
        return format!("session(action=\"get_lessons\", query=\"{q}\")");
    }
    if k.contains("doc") || k == "project_doc" || k.contains("document") {
        if !id.is_empty() {
            return format!("memory(action=\"get_doc\", doc_id=\"{id}\")");
        }
        return format!("memory(action=\"list_docs\", query=\"{q}\")");
    }
    if k.contains("linear") {
        return format!("integration(provider=\"linear\", action=\"issues\", query=\"{q}\")");
    }
    if k.contains("jira") {
        return format!("integration(provider=\"jira\", action=\"issues\", query=\"{q}\")");
    }
    if k.contains("figma") {
        return format!("integration(provider=\"figma\", action=\"files\", query=\"{q}\")");
    }

    if !id.is_empty()
        && (is_event_id_field(id_field) || (id_field == "id" && is_memory_event_kind(k)))
    {
        return format!("memory(action=\"get_event\", event_id=\"{id}\")");
    }

    if is_placeholder_title(&q) || q.starts_with("Memory ") || q.starts_with("Item ") {
        return "session(action=\"ground\", user_message=\"<same as current task>\")".to_string();
    }

    format!("session(action=\"recall\", query=\"{q}\")")
}

fn is_transcript_id_field(field: &str) -> bool {
    matches!(field, "transcript_id" | "session_transcript_id")
}

fn is_event_id_field(field: &str) -> bool {
    matches!(field, "event_id" | "memory_event_id")
}

fn is_doc_id_field(field: &str) -> bool {
    field == "doc_id"
}

fn is_memory_event_kind(kind: &str) -> bool {
    matches!(
        kind,
        "event"
            | "memory_event"
            | "note"
            | "insight"
            | "preference"
            | "uncategorized"
            | "general"
            | "manual_note"
            | "implementation"
            | "operation"
            | "command_execution"
            | "file_operation"
            | "task"
            | "bug"
            | "feature"
            | "plan"
            | "correction"
            | "warning"
            | "frustration"
            | "session_snapshot"
            | "standup"
            | "status_update"
            | "question"
            | "approval"
            | "feedback"
            | "discovery"
            | "achievement"
            | "conversation"
            | "linear_issue"
            | "jira_issue"
            | "figma_file"
            | "figma_comment"
    )
}

/// Render the `[GROUNDING]` user-visible block (empty if no hits).
pub fn format_grounding_block(hits: &[GroundingHit], compact: bool) -> String {
    if hits.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    if compact {
        out.push_str("\n[GROUNDING] Prior work for this message — read BEFORE code search OR clarifying questions:");
        for (i, hit) in hits.iter().enumerate() {
            let hint = action_hint(hit, &hit.search_keywords);
            out.push_str(&format!(
                "\n  {}. {} ({}) → {}",
                i + 1,
                format_hit_label(hit),
                format_score_label(hit),
                hint
            ));
            if hit.historical_status_claim {
                out.push_str(
                    " [historical status claim; verify newer work before treating as current]",
                );
            } else if hit.stale_reason.as_deref() == Some("superseded") {
                out.push_str(" [superseded; follow the successor instead]");
            } else if hit.stale {
                out.push_str(" [verify freshness before relying]");
            }
            if let Some(note) = hit.conflict_note.as_deref() {
                out.push_str(&format!(
                    " [DECISION_CONFLICT: {note}; confirm which stands before relying on either]"
                ));
            }
        }
        out.push_str("\n  RULE: if a hit answers a question you were about to ask the user (which env? which region? which DB? what's the deadline?), READ IT INSTEAD. Asking the user something a runbook/decision/doc/transcript already records is wasted turns.");
        // A mark is explained only where one stands: this block shares its room with the hits.
        if hits.iter().any(|hit| hit.stale) {
            out.push_str("\n  FRESHNESS: time-sensitive hits marked stale-check are evidence, not current truth; refresh with the suggested tool call before planning or implementing from them.");
        }
        if hits.iter().any(|hit| hit.historical_status_claim) {
            out.push_str("\n  HISTORICAL-STATUS: no-output/unexecuted/unanswered snapshots describe prior failure state only; verify newer commits, events, or probes before treating them as current.");
        }
        out.push_str("\n  Skip if irrelevant. session(action=\"ground\", user_message=\"...\") for a one-shot bundle.\n");
    } else {
        out.push_str(
            "🧭 [GROUNDING] Prior work matching your message — read these BEFORE searching code OR asking clarifying questions:\n",
        );
        for (i, hit) in hits.iter().enumerate() {
            let hint = action_hint(hit, &hit.search_keywords);
            out.push_str(&format!(
                "{}. **{}** (kind: `{}`, {})\n   → {}\n",
                i + 1,
                format_hit_label(hit),
                hit.kind,
                format_score_label(hit),
                hint
            ));
            if hit.historical_status_claim {
                out.push_str("   ! Historical status claim: prior no-output/unexecuted/unanswered evidence only. Verify newer work before treating it as current.\n");
            } else if hit.stale_reason.as_deref() == Some("superseded") {
                out.push_str("   ! Superseded: a newer item replaced this one. Use the successor, not this hit.\n");
            } else if hit.stale {
                out.push_str("   ! Time-sensitive and stale: refresh this source before using it to plan or implement.\n");
            }
            if let Some(note) = hit.conflict_note.as_deref() {
                out.push_str(&format!(
                    "   ! Decision conflict: {note}. Confirm with the user which decision stands before relying on either; supersede the loser.\n"
                ));
            }
        }
        out.push_str(
            "\n⚠️ Anti-pattern: asking the user a fact a runbook / decision / doc / transcript already records.\n",
        );
        out.push_str(
            "If a hit above answers a question you were about to ask (which env? which DB? which region? when's the deadline?), READ THE HIT INSTEAD of asking the user. Each redundant clarifying turn costs the user time and breaks flow.\n",
        );
        out.push_str("\nFreshness rule: decisions, transcript continuity, snapshots, plans, and tasks are time-sensitive. When a hit is marked stale-check, use it as a lead and refresh it before relying on it for planning or implementation. Historical-status hits are prior failure/status evidence, not current truth.\n");
        out.push_str("\nSkip if truly irrelevant. Reading 1–2 anchors here often avoids both a multi-pass repo search and a clarifying-question round trip.\n");
        out.push_str("One-shot bundle: `session(action=\"ground\", user_message=\"...\")`.\n\n");
    }
    out
}

/// Build the cross-process summary used by hook nudges.
pub fn grounding_summary(hits: &[GroundingHit]) -> mcp_session::grounding_state::GroundingSummary {
    let mut top_kinds: Vec<String> = Vec::new();
    let mut newest_source_at: Option<DateTime<Utc>> = None;
    let mut oldest_source_at: Option<DateTime<Utc>> = None;

    for hit in hits {
        if !hit.kind.is_empty() && hit.kind != "hit" && !top_kinds.contains(&hit.kind) {
            top_kinds.push(hit.kind.clone());
            if top_kinds.len() >= 4 {
                break;
            }
        }
    }

    for hit in hits {
        let Some(source_at) = hit.source_timestamp else {
            continue;
        };
        newest_source_at = Some(
            newest_source_at
                .map(|current| current.max(source_at))
                .unwrap_or(source_at),
        );
        oldest_source_at = Some(
            oldest_source_at
                .map(|current| current.min(source_at))
                .unwrap_or(source_at),
        );
    }

    mcp_session::grounding_state::GroundingSummary {
        hit_count: hits.len() as u32,
        decision_count: hits
            .iter()
            .filter(|hit| hit.kind.contains("decision"))
            .count() as u32,
        stale_count: hits.iter().filter(|hit| hit.stale).count() as u32,
        newest_source_at: newest_source_at.map(|ts| ts.to_rfc3339()),
        oldest_source_at: oldest_source_at.map(|ts| ts.to_rfc3339()),
        top_kinds,
    }
}

/// Parse recall after normalizing nested metadata (call before `parse_recall_results`).
pub fn parse_recall_results_normalized(mut recall: Value) -> Vec<GroundingHit> {
    normalize_recall_payload(&mut recall);
    parse_recall_results(&recall)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_knowledge_node_is_labelled_by_its_node_type() {
        // #414: preference, constraint and fact nodes all read "[knowledgenode]".
        let hit = serde_json::json!({
            "result_type": "KnowledgeNode",
            "metadata": {"node_type": "constraint", "summary": "Never call the billing API directly"}
        });
        assert_eq!(super::classify_kind(&hit), "constraint");
        let bare = serde_json::json!({"result_type": "KnowledgeNode"});
        assert_eq!(super::classify_kind(&bare), "knowledgenode");
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn drops_subthreshold_hits() {
        let recall = json!({
            "results": [
                { "title": "High", "score": 0.9, "metadata": { "original_type": "transcript" }, "transcript_id": "t1" },
                { "title": "Low", "score": 0.1, "metadata": { "original_type": "transcript" } }
            ]
        });
        let hits = parse_recall_results(&recall);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "High");
    }

    #[test]
    fn metadata_only_title_not_untitled() {
        let recall = json!({
            "results": [{
                "score": 0.9,
                "metadata": {
                    "title": "Untitled",
                    "content_preview": "LLM audit: Gemini routing and Bedrock removal",
                    "event_type": "preference",
                    "occurred_at": "2026-05-12T10:00:00Z"
                }
            }]
        });
        let hits = parse_recall_results_normalized(recall);
        assert_eq!(
            hits[0].title,
            "LLM audit: Gemini routing and Bedrock removal"
        );
        assert_eq!(hits[0].date.as_deref(), Some("2026-05-12"));
        let s = format_grounding_block(&hits, true);
        assert!(!s.contains("→ session(action=\"recall\", query=\"Untitled\")"));
        assert!(s.contains("preference"));
    }

    // The API flags a capture that overlaps another session's recent
    // decision on the same subject. The note must name the other decision
    // so the agent can ask the user which one stands.
    #[test]
    fn decision_conflict_note_names_the_other_decision() {
        let preview = json!({
            "title": "Remove the 9B model and keep only the 27B Qwen lane",
            "possible_conflicts": [{
                "id": "decision-earlier-1",
                "source": "node",
                "summary": "Fallbacks for everything should always be private Qwen 27B first and then private Qwen 9B",
                "relation": "earlier",
                "captured_at": Utc::now().to_rfc3339(),
                "shared_terms": ["27b", "9b", "qwen"],
                "overlap": 0.67
            }]
        });
        let note = decision_conflict_note(&preview).expect("conflict note");
        assert!(note.contains("possible conflict"), "{note}");
        assert!(note.contains("Fallbacks for everything"), "{note}");
        assert!(note.contains("earlier"), "{note}");
        assert!(note.contains("today"), "{note}");
        assert!(decision_conflict_note(&json!({"title": "clean"})).is_none());
        assert!(decision_conflict_note(&json!({"possible_conflicts": []})).is_none());
        assert!(decision_conflict_check_pending(
            &json!({"possible_conflicts_status": "deferred"})
        ));
        assert!(decision_conflict_check_pending(
            &json!({"metadata": {"possible_conflicts_status": "deferred"}})
        ));
        assert!(decision_conflict_check_pending(
            &json!({"decision": {"possible_conflicts_status": "deferred"}})
        ));
        assert!(!decision_conflict_check_pending(
            &json!({"possible_conflicts_status": "checked"})
        ));
        assert!(!decision_conflict_check_pending(
            &json!({"title": "old api"})
        ));
        assert_eq!(
            decision_conflict_check_notice(
                &json!({"data": {"possible_conflicts_status": "unavailable"}})
            )
            .map(|(state, _)| state),
            Some("unavailable")
        );
        assert_eq!(
            decision_conflict_check_notice(
                &json!({"metadata": {"possible_conflicts_status": "deferred"}})
            )
            .map(|(state, _)| state),
            Some("pending")
        );
        assert!(
            decision_conflict_check_notice(&json!({"possible_conflicts_status": "checked"}))
                .is_none()
        );
    }

    #[test]
    fn recall_hit_with_possible_conflicts_is_labelled_and_explained() {
        let recall = json!({
            "results": [{
                "score": 0.9,
                "metadata": {
                    "title": "Remove the 9B model and keep only the 27B Qwen lane",
                    "event_type": "decision",
                    "occurred_at": Utc::now().to_rfc3339(),
                    "possible_conflicts": [{
                        "id": "decision-earlier-1",
                        "source": "node",
                        "summary": "Fallbacks are private Qwen 27B first and then Qwen 9B",
                        "relation": "earlier",
                        "captured_at": Utc::now().to_rfc3339(),
                        "shared_terms": ["27b", "9b", "qwen"],
                        "overlap": 0.67
                    }]
                }
            }]
        });
        let hits = parse_recall_results_normalized(recall);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].conflict_note.is_some());
        assert!(format_hit_label(&hits[0]).contains("conflict-check"));

        let compact = format_grounding_block(&hits, true);
        assert!(compact.contains("DECISION_CONFLICT"), "{compact}");
        assert!(
            compact.contains("Fallbacks are private Qwen 27B"),
            "{compact}"
        );

        let verbose = format_grounding_block(&hits, false);
        assert!(verbose.contains("Decision conflict"), "{verbose}");
        assert!(verbose.contains("supersede the loser"), "{verbose}");
    }

    #[test]
    fn stale_decision_is_labeled_for_refresh() {
        let recall = json!({
            "results": [{
                "score": 0.9,
                "metadata": {
                    "title": "Old deployment target decision",
                    "event_type": "decision",
                    "occurred_at": "2000-01-01T00:00:00Z"
                }
            }]
        });
        let hits = parse_recall_results_normalized(recall);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].stale);
        assert!(hits[0].age_days.unwrap_or_default() > 14);

        let compact = format_grounding_block(&hits, true);
        assert!(compact.contains("stale-check"));
        assert!(compact.contains("verify freshness before relying"));
        assert!(compact.contains("FRESHNESS"));
    }

    #[test]
    fn a_mark_is_explained_only_where_one_stands() {
        let recall = json!({
            "results": [{
                "score": 0.9,
                "metadata": {
                    "title": "Deployment target",
                    "event_type": "decision",
                    "occurred_at": Utc::now().to_rfc3339()
                }
            }]
        });
        let hits = parse_recall_results_normalized(recall);
        assert_eq!(hits.len(), 1);
        let compact = format_grounding_block(&hits, true);
        assert!(compact.contains("Deployment target"), "{compact}");
        assert!(compact.contains("RULE: if a hit answers"), "{compact}");
        assert!(!compact.contains("FRESHNESS"), "{compact}");
        assert!(!compact.contains("HISTORICAL-STATUS"), "{compact}");
    }

    #[test]
    fn stale_operational_telemetry_never_grounds() {
        // The exact regression from 2026-07-01: months-old hook telemetry
        // (permission prompts, stop checkpoints, subagent lifecycle) surfaced
        // as TOP grounding hits at 0.87–0.95, burying real prior work.
        let recall = json!({
            "results": [
                { "score": 0.95, "title": "Permission request",
                  "metadata": { "event_type": "operation", "occurred_at": "2026-02-10T09:00:00Z" } },
                { "score": 0.92, "title": "Stop checkpoint",
                  "metadata": { "event_type": "command_execution", "occurred_at": "2026-04-25T09:00:00Z" } },
                { "score": 0.87, "title": "Subagent finished: explore",
                  "metadata": { "event_type": "file_operation", "occurred_at": "2026-02-10T09:00:00Z" } },
                { "score": 0.82, "title": "Route fast tier by role",
                  "metadata": { "event_type": "decision", "occurred_at": "2026-06-28T09:00:00Z" } }
            ]
        });
        let hits = parse_recall_results(&recall);
        assert_eq!(hits.len(), 1, "only the decision should survive");
        assert_eq!(hits[0].title, "Route fast tier by role");
    }

    #[test]
    fn operational_telemetry_without_timestamp_is_dropped() {
        // Unknown age counts as stale for telemetry — it must prove freshness.
        let recall = json!({
            "results": [{
                "score": 0.95,
                "title": "Permission request",
                "metadata": { "event_type": "operation" }
            }]
        });
        assert!(parse_recall_results(&recall).is_empty());
    }

    #[test]
    fn fresh_operational_event_still_grounds() {
        // A telemetry event from moments ago can be legitimate continuity
        // context (e.g. "the command you just ran"); only aged ones drop.
        let recall = json!({
            "results": [{
                "score": 0.9,
                "title": "Command executed",
                "metadata": {
                    "event_type": "operation",
                    "occurred_at": Utc::now().to_rfc3339()
                }
            }]
        });
        let hits = parse_recall_results(&recall);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn no_output_snapshot_is_historical_status_even_when_recent() {
        let now = Utc::now().to_rfc3339();
        let recall = json!({
            "results": [{
                "score": 0.99,
                "title": "Deployment request remains fully unexecuted",
                "event_type": "session_snapshot",
                "event_id": "snapshot-1",
                "occurred_at": now,
                "content": "Assistant produced no response and the checklist was not executed."
            }]
        });

        let hits = parse_recall_results(&recall);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].historical_status_claim);
        assert!(hits[0].stale);
        assert_eq!(hits[0].age_days, Some(0));

        let compact = format_grounding_block(&hits, true);
        assert!(compact.contains("historical-status"));
        assert!(compact.contains("historical status claim"));
        assert!(compact.contains("verify newer work"));
        assert!(compact.contains("HISTORICAL-STATUS"));
    }

    #[test]
    fn historical_status_snapshots_rank_below_non_status_hits() {
        let now = Utc::now().to_rfc3339();
        let recall = json!({
            "results": [
                {
                    "score": 0.99,
                    "title": "Setup request remains fully unexecuted",
                    "event_type": "session_snapshot",
                    "event_id": "snapshot-1",
                    "occurred_at": now,
                    "content": "Assistant produced no output."
                },
                {
                    "score": 0.70,
                    "title": "Completed setup and release verification",
                    "event_type": "implementation",
                    "event_id": "impl-1",
                    "occurred_at": now
                }
            ]
        });

        let hits = parse_recall_results(&recall);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Completed setup and release verification");
        assert!(!hits[0].historical_status_claim);
        assert!(hits[1].historical_status_claim);
    }

    #[test]
    fn superseded_decision_is_stale_with_reason_even_when_recent() {
        let today = Utc::now().format("%Y-%m-%dT00:00:00Z").to_string();
        let recall = json!({
            "results": [{
                "score": 0.9,
                "metadata": {
                    "title": "Use Postgres for the ledger",
                    "event_type": "decision",
                    "occurred_at": today,
                    "superseded_by": "11111111-1111-4111-8111-111111111111"
                }
            }, {
                "score": 0.8,
                "id": "22222222-2222-4222-8222-222222222222",
                "status": "superseded",
                "metadata": {
                    "title": "Use Redis for the ledger",
                    "event_type": "decision",
                    "occurred_at": today
                }
            }]
        });
        let hits = parse_recall_results_normalized(recall);
        assert_eq!(hits.len(), 2);
        for hit in &hits {
            assert!(hit.stale, "{hit:?}");
            assert_eq!(hit.stale_reason.as_deref(), Some("superseded"));
        }
        let compact = format_grounding_block(&hits, true);
        assert!(compact.contains("superseded"));
        assert!(compact.contains("[superseded; follow the successor instead]"));
        let serialized = serde_json::to_value(&hits[0]).unwrap();
        assert_eq!(serialized["stale"], true);
        assert_eq!(serialized["stale_reason"], "superseded");
    }

    #[test]
    fn durable_doc_with_old_date_is_not_marked_stale() {
        let recall = json!({
            "results": [{
                "score": 0.9,
                "metadata": {
                    "title": "Legacy runbook",
                    "original_type": "doc",
                    "occurred_at": "2000-01-01T00:00:00Z"
                }
            }]
        });
        let hits = parse_recall_results_normalized(recall);
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].stale);

        let compact = format_grounding_block(&hits, true);
        let hit_line = compact
            .lines()
            .find(|line| line.contains("Legacy runbook"))
            .expect("grounding block should include the doc hit");
        assert!(!hit_line.contains("stale-check"));
    }

    #[test]
    fn format_empty_when_no_hits() {
        assert!(format_grounding_block(&[], true).is_empty());
    }

    #[test]
    fn a_hit_from_a_linked_workspace_says_where_it_came_from() {
        let recall = json!({"results": [{
            "id": "11111111-1111-1111-1111-111111111111",
            "score": 0.9,
            "result_type": "Event",
            "metadata": {
                "title": "Use Stripe Billing for seats",
                "event_type": "decision",
                "linked": true,
                "workspace_name": "Product",
                "workspace_id": "22222222-2222-2222-2222-222222222222"
            }
        }]});
        let hits = parse_recall_results_with_policy(&recall, false);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source_workspace.as_deref(), Some("Product"));
        assert!(format_hit_label(&hits[0]).contains("from Product"));
    }

    #[test]
    fn format_includes_action_hints() {
        let hits = vec![GroundingHit {
            kind: "transcript".to_string(),
            title: "Fix auth".to_string(),
            score: 0.8,
            retrieval_provenance: None,
            source_project_id: None,
            id_hint: Some("abc".to_string()),
            id_field: Some("transcript_id".to_string()),
            date: None,
            source_timestamp: None,
            age_days: None,
            stale: false,
            stale_reason: None,
            historical_status_claim: false,
            conflict_note: None,
            source_workspace: None,
            search_keywords: "Fix auth".to_string(),
        }];
        let s = format_grounding_block(&hits, true);
        assert!(s.contains("[GROUNDING]"));
        assert!(s.contains("get_transcript"));
        assert!(s.contains("abc"));
    }

    #[test]
    fn unknown_generic_id_falls_back_to_recall_not_get_event() {
        let recall = json!({
            "results": [
                { "title": "Stale search hit", "score": 0.9, "kind": "hit", "id": "not-an-event" }
            ]
        });
        let hits = parse_recall_results(&recall);
        let s = format_grounding_block(&hits, true);
        assert!(s.contains("session(action=\"recall\"") || s.contains("session(action=\"ground\""));
        assert!(!s.contains("get_event"));
    }

    #[test]
    fn explicit_event_id_still_uses_get_event() {
        let recall = json!({
            "results": [
                { "title": "Saved note", "score": 0.9, "event_type": "note", "event_id": "evt-1" }
            ]
        });
        let hits = parse_recall_results(&recall);
        let s = format_grounding_block(&hits, true);
        assert!(s.contains("memory(action=\"get_event\", event_id=\"evt-1\")"));
    }

    #[test]
    fn grounding_block_warns_against_redundant_clarifying_questions() {
        let hits = vec![GroundingHit {
            kind: "doc".to_string(),
            title: "Prod DB migration runbook".to_string(),
            score: 0.95,
            retrieval_provenance: None,
            source_project_id: None,
            id_hint: Some("doc-1".to_string()),
            id_field: Some("doc_id".to_string()),
            date: Some("2026-05-10".to_string()),
            source_timestamp: None,
            age_days: None,
            stale: false,
            stale_reason: None,
            historical_status_claim: false,
            conflict_note: None,
            source_workspace: None,
            search_keywords: "Prod DB migration runbook".to_string(),
        }];

        let verbose = format_grounding_block(&hits, false);
        assert!(
            verbose.contains("clarifying question") || verbose.contains("clarifying questions"),
            "verbose grounding block must mention clarifying questions"
        );
        assert!(
            verbose.to_lowercase().contains("anti-pattern"),
            "verbose grounding block must call out the anti-pattern"
        );
        assert!(
            verbose.contains("READ THE HIT INSTEAD"),
            "verbose grounding block must give a directive to read the hit"
        );

        let compact = format_grounding_block(&hits, true);
        assert!(
            compact.to_lowercase().contains("clarifying question"),
            "compact grounding block must mention clarifying questions"
        );
        assert!(
            compact.contains("READ IT INSTEAD"),
            "compact grounding block must give a directive to read the hit"
        );
    }

    #[test]
    fn conversation_event_id_uses_get_event_not_get_transcript() {
        let recall = json!({
            "results": [
                { "title": "Saved conversation event", "score": 0.9, "event_type": "conversation", "event_id": "evt-2" }
            ]
        });
        let hits = parse_recall_results(&recall);
        let s = format_grounding_block(&hits, true);
        assert!(s.contains("memory(action=\"get_event\", event_id=\"evt-2\")"));
        assert!(!s.contains("get_transcript"));
    }

    #[test]
    fn feed_item_hits_route_to_the_feed_tool() {
        let recall = json!({
            "results": [
                {
                    "score": 0.95,
                    "feed_id": "11111111-1111-1111-1111-111111111111",
                    "feed_name": "Engineering",
                    "item_id": "22222222-2222-2222-2222-222222222222",
                    "item_kind": "decision",
                    "title": "Auth refactor decided",
                    "summary": "Rotating JWTs everywhere",
                    "occurred_at": "2099-01-01T00:00:00Z"
                },
                { "title": "Feed digest", "score": 0.9, "kind": "feed_item" }
            ]
        });
        let hits = parse_recall_results(&recall);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.kind == "feed_item"));
        assert_eq!(hits[0].id_field.as_deref(), Some("feed_id"));

        let block = format_grounding_block(&hits, true);
        assert!(block
            .contains("feed(action=\"items\", feed_id=\"11111111-1111-1111-1111-111111111111\")"));
        assert!(block.contains("feed(action=\"ground\", query=\""));
        assert!(!block.contains("get_event"));
    }
}
#[test]
fn ordinal_rank_is_not_relevance_and_shadow_does_not_change_serving() {
    let payload = serde_json::json!({"results":[{
        "id":"unrelated", "title":"Old unrelated work", "score":0.95,
        "metadata":{"retrieval_provenance":{"score_kind":"rank_decay","rank":1,
            "query_term_matches":0,"lexical_query_coverage":0.0}}
    }]});
    let outcome = recall_with_shadow(payload.clone(), None);
    assert_eq!(outcome.hits.len(), 1);
    assert_eq!(outcome.shadow_hit_count, 0);
    assert_eq!(outcome.selection_mode, "shadow");
    let text = format_grounding_block(&outcome.hits, true);
    assert!(text.contains("rank 1; relevance uncalibrated"));
    assert!(!text.contains("score 0.95"));
    assert!(parse_recall_results_with_policy(&payload, true).is_empty());
}

#[test]
fn matching_historical_evidence_is_not_demoted_in_candidate_policy() {
    let payload = serde_json::json!({"results":[
        {"id":"old", "title":"Prior routing failure", "event_type":"session_snapshot", "score":0.95,
         "content":"Work stopped, no output", "occurred_at":"2025-01-01T00:00:00Z",
         "metadata":{"retrieval_provenance":{"score_kind":"rank_decay","rank":1,"query_term_matches":2,"lexical_query_coverage":1.0}}},
        {"id":"new", "title":"Current routing", "score":0.92,
         "metadata":{"retrieval_provenance":{"score_kind":"rank_decay","rank":2,"query_term_matches":1,"lexical_query_coverage":0.5}}}
    ]});
    let hits = parse_recall_results_with_policy(&scoped_test_payload(payload), true);
    assert_eq!(hits[0].id_hint.as_deref(), Some("old"));
    assert!(hits[0].stale);
}

#[test]
fn retrieval_outcomes_distinguish_empty_from_unavailable() {
    let empty = recall_with_shadow(serde_json::json!({"results":[]}), None);
    assert_eq!(empty.status, "no_evidence");
    assert_eq!(GroundingRecall::unavailable().status, "unavailable");
    assert_eq!(GroundingRecall::disabled().status, "disabled");
}

#[test]
fn legacy_scores_are_served_compatibly_but_not_candidate_evidence() {
    let payload =
        serde_json::json!({"results":[{"id":"legacy","title":"Legacy hit","score":0.99}]});
    let outcome = recall_with_shadow(payload, None);
    assert_eq!(outcome.hits.len(), 1);
    assert_eq!(outcome.shadow_hit_count, 0);
    assert!(format_grounding_block(&outcome.hits, true).contains("relevance uncalibrated"));
}

#[test]
fn candidate_deduplication_respects_source_project() {
    let item = |project| {
        serde_json::json!({"id":"projection","source_entity_id":"canonical","source_project_id":project,
        "title":"Matching work","score":0.95,"metadata":{"retrieval_provenance":{
            "score_kind":"rank_decay","query_term_matches":1,"lexical_query_coverage":1.0}}})
    };
    let outcome = recall_with_shadow(
        scoped_test_payload(serde_json::json!({"results":[item("a"),item("a"),item("b")]})),
        None,
    );
    assert_eq!(outcome.hits.len(), 3);
    assert_eq!(outcome.shadow_hit_count, 2);
}

#[test]
fn irrelevant_projection_cannot_hide_a_relevant_canonical_hit() {
    let item = |matches, coverage| {
        serde_json::json!({"id":"projection","source_entity_id":"canonical",
        "title":"Prior work","score":0.95,"metadata":{"retrieval_provenance":{
            "score_kind":"rank_decay","query_term_matches":matches,"lexical_query_coverage":coverage}}})
    };
    let outcome = recall_with_shadow(
        scoped_test_payload(serde_json::json!({"results":[item(0, 0.0),item(1, 1.0)]})),
        None,
    );
    assert_eq!(outcome.hits.len(), 2);
    assert_eq!(outcome.shadow_hit_count, 1);
}

#[test]
fn session_selection_never_changes_cached_or_served_bundle() {
    let payload = serde_json::json!({"results":[
        {"id":"one", "title":"Same subject", "score":0.95,"session_id":"one",
         "metadata":{"retrieval_provenance":{"score_kind":"rank_decay","query_term_matches":1,"lexical_query_coverage":1.0}}},
        {"id":"two", "title":"Same subject", "score":0.92,"session_id":"two",
         "metadata":{"retrieval_provenance":{"score_kind":"rank_decay","query_term_matches":1,"lexical_query_coverage":1.0}}}
    ]});
    let payload = scoped_test_payload(payload);
    let a = recall_with_shadow(payload.clone(), Some("one"));
    let b = recall_with_shadow(payload.clone(), Some("two"));
    assert_eq!(a.hits[0].id_hint, b.hits[0].id_hint);
    assert_eq!(payload["results"][0]["id"], "one");
}

#[test]
fn candidate_rejects_priority_flooding_without_hiding_relevant_evidence() {
    let mut results: Vec<Value> = (0..100).map(|i| serde_json::json!({
        "id":format!("irrelevant-{i}"),"title":"Priority reminder","priority":"critical","score":0.99,
        "retrieval_provenance":{"score_kind":"rank_decay","query_term_matches":0,"lexical_query_coverage":0.0}
    })).collect();
    results.push(serde_json::json!({"id":"relevant","title":"Matching current work","score":0.3,
        "retrieval_provenance":{"score_kind":"rank_decay","query_term_matches":1,"lexical_query_coverage":1.0}}));
    let selected = replay_selection(
        scoped_test_payload(serde_json::json!({"results":results})),
        None,
        true,
    );
    assert_eq!(selected.hits.len(), 1);
    assert_eq!(selected.hits[0].id_hint.as_deref(), Some("relevant"));
    assert_eq!(selected.legacy_hit_count, 5);
    assert_eq!(selected.overlap_count, 0);
}

#[test]
fn selection_telemetry_cannot_export_query_or_source_identity() {
    let outcome = recall_with_shadow(
        serde_json::json!({"results":[{"id":"private-id","title":"private title","score":0.9,"project_id":"private-project"}]}),
        None,
    );
    let metrics = outcome.telemetry().to_string();
    assert!(!metrics.contains("private"));
    assert!(metrics.contains(rollout::POLICY_REVISION));
}

#[cfg(test)]
fn scoped_test_payload(mut payload: Value) -> Value {
    payload["query"] = serde_json::json!("routing history");
    payload["workspace_id"] = serde_json::json!("00000000-0000-0000-0000-000000000010");
    payload["project_id"] = Value::Null;
    for item in payload["results"].as_array_mut().unwrap() {
        let matches = retrieval_provenance(item)
            .and_then(|p| p.get("query_term_matches"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let source_project = match item.get("source_project_id").and_then(Value::as_str) {
            Some("a") => serde_json::json!("00000000-0000-0000-0000-000000000020"),
            Some("b") => serde_json::json!("00000000-0000-0000-0000-000000000030"),
            _ => Value::Null,
        };
        item.as_object_mut().unwrap().remove("retrieval_provenance");
        item["metadata"]["retrieval_provenance"] = serde_json::json!({
            "version":2,"evidence_source":"primary_authorized_display",
            "score_kind":"uncalibrated","calibration":"uncalibrated",
            "query_sha256":hex::encode(Sha256::digest(b"routing history")),
            "query_term_matches":matches,"query_term_count":2,"lexical_query_coverage":matches as f64/2.0,
            "source_scope":{"workspace_id":"00000000-0000-0000-0000-000000000010","project_id":source_project}
        });
    }
    payload
}

#[test]
fn candidate_requires_query_bound_primary_evidence_and_explicit_source_scope() {
    let payload = scoped_test_payload(serde_json::json!({"results":[{
        "id":"current","title":"Routing history","score":0.95,"source_project_id":"a",
        "metadata":{"retrieval_provenance":{"query_term_matches":1}}
    }]}));
    let selected = replay_selection(payload.clone(), None, true);
    assert_eq!(selected.hits.len(), 1);
    assert_eq!(
        selected.hits[0].source_project_id.as_deref(),
        Some("00000000-0000-0000-0000-000000000020")
    );
    for (field, value) in [
        ("version", serde_json::json!(1)),
        ("evidence_source", serde_json::json!("vector_payload")),
        ("score_kind", serde_json::json!("rank_decay")),
        ("calibration", Value::Null),
        ("query_sha256", serde_json::json!("0".repeat(64))),
        ("query_term_matches", serde_json::json!(3)),
        ("query_term_count", serde_json::json!(0)),
        ("lexical_query_coverage", serde_json::json!(1.0)),
        ("source_scope", Value::Null),
        (
            "source_scope",
            serde_json::json!({"workspace_id":"00000000-0000-0000-0000-000000000010"}),
        ),
        (
            "source_scope",
            serde_json::json!({"workspace_id":"00000000-0000-0000-0000-000000000011","project_id":null}),
        ),
    ] {
        let mut invalid = payload.clone();
        invalid["results"][0]["metadata"]["retrieval_provenance"][field] = value;
        assert!(
            replay_selection(invalid.clone(), None, true)
                .hits
                .is_empty(),
            "accepted invalid {field}"
        );
        assert_eq!(
            recall_with_shadow(invalid, None).hits.len(),
            1,
            "legacy serving changed"
        );
    }
    for (field, value) in [
        ("query", serde_json::json!("different request")),
        (
            "workspace_id",
            serde_json::json!("00000000-0000-0000-0000-000000000011"),
        ),
        (
            "project_id",
            serde_json::json!("00000000-0000-0000-0000-000000000030"),
        ),
    ] {
        let mut invalid = payload.clone();
        invalid[field] = value;
        assert!(
            replay_selection(invalid, None, true).hits.is_empty(),
            "accepted foreign {field}"
        );
    }
    let mut no_scope = payload.clone();
    no_scope.as_object_mut().unwrap().remove("project_id");
    assert!(replay_selection(no_scope, None, true).hits.is_empty());
}
