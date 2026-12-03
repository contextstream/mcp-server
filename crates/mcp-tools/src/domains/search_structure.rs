//! Structure questions about a named symbol, answered from the code graph.
//!
//! "Who calls X" and "what breaks if I change X", recognised by their form
//! in [`crate::domains::search_query_kind::structure_question`], are
//! answered by the same API endpoints the `graph` tool reads, in the shape of
//! a search answer:
//!
//! - callers: the graph's usages of X (`/graph/usages`, limit 100, the
//!   API's maximum). Each edge that is a call is a row: the calling function
//!   (or module) at the line where the graph says it is defined (the graph
//!   keeps no line for the call itself), with its id. Edges that are no call
//!   (an import, a reference) are counted apart. The API matches a bare name
//!   against every function of that name, so the answer says it lists the
//!   calls to the functions named X; a target written as the graph's id
//!   (`path/to/file.go::X`) addresses one function.
//! - impact: the graph's impact analysis (`/graph/impact-analysis`) asked
//!   for a `modify` change, three levels: every function on a path of
//!   callers up to three calls away, one row per function (file and name;
//!   the endpoint gives no line), sorted, without X itself, and the modules
//!   on those paths counted. (Its default change type, `modify_signature`,
//!   returns the direct callers only. The walk enumerates caller paths,
//!   every length up to the depth asked, so ten levels, the API's maximum,
//!   has no known bound on a real project: not asked until the API bounds
//!   it.)
//!
//! One API request each, plus the graph's build status at most once a
//! minute per project. The graph answers only what it can answer for sure;
//! otherwise the ordinary search answers and the outcome is recorded: the
//! graph does not hold the symbol, it holds it with no caller (the search
//! answer says so in a line), it is being built (stale), the question names
//! a definition the graph cannot address (`Type.method`), or the request
//! failed or timed out. `graph_billed` records whether the request was
//! charged: 1 when the API answered it (a 404 included: the charge comes
//! before the lookup; an answer from the API's cache is not charged, which
//! the client cannot see, so 1 is at most one charge), 0 when no request was
//! sent or the API refused it before the charge (400, 401, 402, 403, 429),
//! `unknown` when it failed otherwise or the wait ran out.
//!
//! The API's next answers add fields that make these answers exact; each is
//! read when present ([`graph_exactness`], the one place that reads them)
//! and an answer without them reads as before: for usages the true total
//! and the page (a page past the first is asked with `offset` once the
//! endpoint has been seen to page for the project), the definitions a name
//! matched (named when more than one, each row marked with the one it
//! calls), and what the name is (`target_state`: a type is said to be one,
//! outcome `not_a_function`); for impact the walk's depth, whether modules
//! were walked and whether it was cut, each function's file and line, and
//! the definitions matched (left out of the rows exactly; more than the API
//! analyses is said); for the status, whether the code index is newer than
//! the graph.

use mcp_client::stage_timings::record_stage;
use mcp_client::{ContextStreamClient, GraphImpactParams};
use mcp_types::Error;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(crate) use crate::domains::search_query_kind::{
    structure_question, StructureAsk, StructureQuestion,
};

/// The most rows the usages endpoint returns (it clamps to 1..=100).
pub(crate) const GRAPH_USAGES_LIMIT: i64 = 100;

/// How many levels of callers an impact answer walks. The API walks up to
/// ten, enumerating every caller path, which has no known bound at ten.
pub(crate) const GRAPH_IMPACT_DEPTH: i64 = 3;

/// How long a graph status read is trusted for one project.
const GRAPH_STATUS_TTL: Duration = Duration::from_secs(60);

/// One row of a graph answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphRow {
    pub(crate) id: Option<String>,
    pub(crate) file_path: String,
    /// The line where the graph says the calling function is defined, when
    /// it has one: not the line of the call.
    pub(crate) line: Option<i64>,
    /// The calling (or affected) function or module.
    pub(crate) name: String,
    /// `function`, or what else the caller is (`module`).
    pub(crate) node_type: String,
    /// Which matched definition this row calls, when the API says
    /// (`target_id`).
    pub(crate) target_id: Option<String>,
}

/// A definition the API matched for the target (`matched_targets`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MatchedTarget {
    pub(crate) id: String,
    pub(crate) file_path: String,
    pub(crate) start_line: Option<i64>,
}

/// What the API's newer answers add beside the rows. Every field is
/// optional: an answer without them is read exactly as before. This is the
/// one place that reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GraphExactness {
    /// `total_usages` and `total_usages_is_lower_bound`.
    pub(crate) total: Option<(u64, bool)>,
    /// `offset`: the page's first row.
    pub(crate) offset: Option<u64>,
    /// `has_more`.
    pub(crate) has_more: Option<bool>,
    /// `matched_targets`.
    pub(crate) matched: Option<Vec<MatchedTarget>>,
    /// `matched_targets_truncated`.
    pub(crate) matched_truncated: bool,
    /// `matched_targets_cap`.
    pub(crate) matched_cap: Option<u64>,
    /// `target_state`.
    pub(crate) target_state: Option<String>,
    /// `target_kinds`.
    pub(crate) target_kinds: Vec<String>,
    /// `analysis.includes_modules`.
    pub(crate) includes_modules: Option<bool>,
    /// `analysis.depth_limit`.
    pub(crate) depth_limit: Option<u64>,
    /// `analysis.cut`.
    pub(crate) cut: bool,
    /// `affected_function_details`: each id's file and line.
    pub(crate) details: HashMap<String, (String, Option<i64>)>,
}

fn matched_target(value: &Value) -> Option<MatchedTarget> {
    let id = value.get("id").and_then(Value::as_str)?.to_string();
    let file_path = value
        .get("file_path")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            id.rsplit_once("::")
                .map_or("", |(path, _)| path)
                .to_string()
        });
    Some(MatchedTarget {
        id,
        file_path,
        start_line: value.get("start_line").and_then(Value::as_i64),
    })
}

/// Read what a usages or impact answer adds beside its rows.
pub(crate) fn graph_exactness(answer: &Value) -> GraphExactness {
    let answer = payload(answer);
    let flag = |key: &str| answer.get(key).and_then(Value::as_bool);
    let analysis = answer.get("analysis").filter(|value| value.is_object());
    GraphExactness {
        total: answer
            .get("total_usages")
            .and_then(Value::as_u64)
            .map(|total| (total, flag("total_usages_is_lower_bound").unwrap_or(false))),
        offset: answer.get("offset").and_then(Value::as_u64),
        has_more: flag("has_more"),
        matched: answer
            .get("matched_targets")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(matched_target).collect()),
        matched_truncated: flag("matched_targets_truncated").unwrap_or(false),
        matched_cap: answer.get("matched_targets_cap").and_then(Value::as_u64),
        target_state: answer
            .get("target_state")
            .and_then(Value::as_str)
            .map(str::to_string),
        target_kinds: answer
            .get("target_kinds")
            .and_then(Value::as_array)
            .map(|kinds| {
                kinds
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        includes_modules: analysis
            .and_then(|analysis| analysis.get("includes_modules"))
            .and_then(Value::as_bool),
        depth_limit: analysis
            .and_then(|analysis| analysis.get("depth_limit"))
            .and_then(Value::as_u64),
        cut: analysis
            .and_then(|analysis| analysis.get("cut"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        details: answer
            .get("affected_function_details")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(matched_target)
                    .map(|detail| (detail.id, (detail.file_path, detail.start_line)))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// The graph's answer to a structure question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StructureAnswer {
    pub(crate) question: StructureQuestion,
    /// What the graph was asked for: the bare name, or one function's id.
    pub(crate) target: String,
    pub(crate) rows: Vec<GraphRow>,
    /// The graph returned as many rows as it returns at most: the list can
    /// be longer.
    pub(crate) capped: bool,
    /// How many rows the API returned (calls and other uses).
    pub(crate) returned: usize,
    /// Edges into the target that are no call (imports, references).
    pub(crate) other_uses: usize,
    /// For impact: modules affected beside the functions.
    pub(crate) modules: usize,
    /// The API's own sentence when a name is shared by several functions.
    pub(crate) shared_note: Option<String>,
    /// What the API's newer answers add, when present.
    pub(crate) exact: GraphExactness,
    /// The graph's status says the code index is newer than the graph.
    pub(crate) index_newer: bool,
}

/// Why the graph did not answer, as a measurement reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphFallback {
    UnknownSymbol,
    /// The graph holds the name but lists no call into it.
    NoCallers,
    /// The graph holds the name only as something other than a function.
    NotAFunction,
    /// A page past the first was asked and the answer did not say which.
    NoPaging,
    Ambiguous,
    Stale,
    Error,
    Timeout,
}

impl GraphFallback {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::UnknownSymbol => "unknown_symbol",
            Self::NoCallers => "no_callers",
            Self::NotAFunction => "not_a_function",
            Self::NoPaging => "no_paging",
            Self::Ambiguous => "ambiguous",
            Self::Stale => "stale",
            Self::Error => "error",
            Self::Timeout => "timeout",
        }
    }
}

/// The graph did not answer: why, and the line the ordinary search answer
/// starts its rows with, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphMiss {
    pub(crate) why: GraphFallback,
    pub(crate) note: Option<String>,
}

impl From<GraphFallback> for GraphMiss {
    fn from(why: GraphFallback) -> Self {
        Self { why, note: None }
    }
}

/// The target the graph is asked for: the bare name, or, when the question
/// writes the graph's id (`path/to/file.go::Name`, `path/to/file.go::Type.method`),
/// that id. A qualifier the graph cannot address (`Type.method` alone,
/// `module::name`) is no target: one merged set of every function of that
/// name must not be answered for it.
pub(crate) fn graph_target(question: &StructureQuestion) -> Result<String, GraphFallback> {
    match question.qualifier.as_deref() {
        None => Ok(question.symbol.clone()),
        Some(qualifier) if qualifier.contains('/') || looks_like_file(qualifier) => {
            Ok(format!("{qualifier}::{}", question.symbol))
        }
        Some(_) => Err(GraphFallback::Ambiguous),
    }
}

fn looks_like_file(text: &str) -> bool {
    text.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && (1..=5).contains(&extension.len())
            && extension.chars().all(|ch| ch.is_ascii_lowercase())
    })
}

/// The answer's payload, with or without the API's `data` envelope.
fn payload(answer: &Value) -> &Value {
    answer
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(answer)
}

/// The rows of a usages answer: every edge that is a call, once per caller
/// id (and matched definition); the other edges counted.
pub(crate) fn usages_rows(usages: &Value) -> (Vec<GraphRow>, usize, usize) {
    let all = payload(usages)
        .get("usages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut rows: Vec<GraphRow> = Vec::new();
    let mut other_uses = 0usize;
    for usage in all {
        let text = |key: &str| usage.get(key).and_then(Value::as_str).unwrap_or_default();
        if !text("usage_type").eq_ignore_ascii_case("calls") {
            other_uses += 1;
            continue;
        }
        let row = GraphRow {
            id: Some(text("id").to_string()).filter(|id| !id.is_empty()),
            file_path: text("file_path").to_string(),
            line: usage.get("line_number").and_then(Value::as_i64),
            name: text("name").to_string(),
            node_type: Some(text("node_type").to_ascii_lowercase())
                .filter(|kind| !kind.is_empty())
                .unwrap_or_else(|| "function".to_string()),
            target_id: Some(text("target_id").to_string()).filter(|id| !id.is_empty()),
        };
        // One row per caller: by its id, else by where and what it is.
        let known = rows.iter().any(|known| {
            known.target_id == row.target_id
                && match (&known.id, &row.id) {
                    (Some(a), Some(b)) => a == b,
                    _ => {
                        known.file_path == row.file_path
                            && known.name == row.name
                            && known.line == row.line
                    }
                }
        });
        if !known {
            rows.push(row);
        }
    }
    (rows, other_uses, all.len())
}

/// The rows of an impact answer: one per affected function id
/// (`path::name`), sorted by file and name (the API's set has no order),
/// without the functions that were the target: the definitions the API says
/// it matched when it says so; else the id asked for, or, for a bare name,
/// every function of that name (the API answers for all of them, and a
/// walk holds each target). A row's file and line are the API's details
/// when it gives them.
pub(crate) fn impact_rows(
    impact: &Value,
    symbol: &str,
    target: &str,
) -> (Vec<GraphRow>, usize, String) {
    let exact = graph_exactness(impact);
    let impact = payload(impact);
    let is_target = |id: &str| {
        if let Some(matched) = &exact.matched {
            return matched.iter().any(|known| known.id == id);
        }
        if target != symbol {
            return id == target;
        }
        let name = id.rsplit_once("::").map_or(id, |(_, name)| name);
        name == symbol || name.ends_with(&format!(".{symbol}"))
    };
    let mut rows: Vec<GraphRow> = impact
        .get("affected_functions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .filter(|id| !is_target(id))
        .map(|id| {
            let (file_path, name) = id.rsplit_once("::").unwrap_or(("", id));
            let (file_path, line) = match exact.details.get(id) {
                Some((path, line)) if !path.is_empty() => (path.clone(), *line),
                Some((_, line)) => (file_path.to_string(), *line),
                None => (file_path.to_string(), None),
            };
            GraphRow {
                id: Some(id.to_string()),
                file_path,
                line,
                name: name.to_string(),
                node_type: "function".to_string(),
                target_id: None,
            }
        })
        .collect();
    rows.sort_by(|a, b| (&a.file_path, &a.name, &a.id).cmp(&(&b.file_path, &b.name, &b.id)));
    rows.dedup();
    let modules = impact
        .get("affected_modules")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let first_recommendation = impact
        .get("recommendations")
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    (rows, modules, first_recommendation)
}

/// A project's graph status as read: whether it is current, and whether
/// the status says the code index is newer than the graph (when it says).
#[derive(Debug, Clone, Copy)]
struct GraphStatus {
    current: bool,
    index_newer: bool,
}

fn graph_status_cache() -> &'static Mutex<HashMap<Uuid, (Instant, GraphStatus)>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<Uuid, (Instant, GraphStatus)>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether the project's graph is built and current, as the `graph` tool
/// reads it (its build status and node count), and `index_newer_than_graph`
/// when the status has it. Read at most once a minute per project.
async fn graph_status(
    client: &ContextStreamClient,
    project_id: Uuid,
) -> Result<GraphStatus, Error> {
    if let Some((at, status)) = graph_status_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&project_id).copied())
    {
        if at.elapsed() < GRAPH_STATUS_TTL {
            return Ok(status);
        }
    }
    let answer = client.graph_status(Some(project_id)).await?;
    let status = GraphStatus {
        current: crate::domains::graph::graph_not_ready(&answer).is_none(),
        index_newer: payload(&answer)
            .get("index_newer_than_graph")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    if let Ok(mut cache) = graph_status_cache().lock() {
        cache.insert(project_id, (Instant::now(), status));
    }
    Ok(status)
}

fn usages_paging_seen() -> &'static Mutex<HashSet<Uuid>> {
    static SEEN: std::sync::OnceLock<Mutex<HashSet<Uuid>>> = std::sync::OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Whether the usages endpoint has been seen to page for this project (its
/// answer says which `offset` it starts at). Until then a page past the
/// first is not asked of it: an API that ignores `offset` would answer the
/// first page again.
pub(crate) fn usages_endpoint_pages(project_id: Uuid) -> bool {
    usages_paging_seen()
        .lock()
        .is_ok_and(|seen| seen.contains(&project_id))
}

/// What a graph request was charged, as `graph_billed` records it.
fn billed(answer: &Result<Value, Error>) -> Value {
    match answer {
        Ok(_) | Err(Error::Http { status: 404, .. }) => Value::from(1),
        Err(Error::Http {
            status: 400 | 401 | 402 | 403 | 429,
            ..
        }) => Value::from(0),
        Err(_) => Value::from("unknown"),
    }
}

fn fallback_of(error: &Error) -> GraphFallback {
    if crate::domains::graph::error_says_target_not_in_graph(error)
        || matches!(error, Error::Http { status: 404, .. })
    {
        GraphFallback::UnknownSymbol
    } else {
        GraphFallback::Error
    }
}

/// Ask the graph the question: one request (and the build status at most
/// once a minute). `offset` is the first usage asked for (0 but for a page
/// of a callers answer). `Err` says why the graph does not answer.
pub(crate) async fn answer_structure_question(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Uuid,
    question: StructureQuestion,
    offset: usize,
) -> Result<StructureAnswer, GraphMiss> {
    record_stage("graph_billed", Value::from(0));
    let target = graph_target(&question)?;
    // Sent from here on; dropped by the wait, it may have been charged.
    record_stage("graph_billed", Value::from("unknown"));
    let read = async {
        match question.ask {
            StructureAsk::Callers => {
                client
                    .graph_usages_page(
                        &target,
                        "function",
                        Some(project_id),
                        Some(GRAPH_USAGES_LIMIT),
                        (offset > 0).then_some(offset as i64),
                    )
                    .await
            }
            StructureAsk::Impact => {
                client
                    .graph_impact(GraphImpactParams {
                        target_id: target.clone(),
                        element_name: question.symbol.clone(),
                        target_type: Some("function".to_string()),
                        workspace_id,
                        project_id: Some(project_id),
                        change_type: Some("modify".to_string()),
                        max_depth: Some(GRAPH_IMPACT_DEPTH),
                    })
                    .await
            }
        }
    };
    let (status, answer) = tokio::join!(graph_status(client, project_id), read);
    record_stage("graph_billed", billed(&answer));
    let status = status.map_err(|_| GraphFallback::Error)?;
    if !status.current {
        return Err(GraphFallback::Stale.into());
    }
    let answer = answer.map_err(|error| fallback_of(&error))?;
    if question.ask == StructureAsk::Callers && payload(&answer).get("offset").is_some() {
        if let Ok(mut seen) = usages_paging_seen().lock() {
            seen.insert(project_id);
        }
    }
    structure_answer(question, target, &answer, offset, status.index_newer)
}

/// The answer from what the graph returned.
pub(crate) fn structure_answer(
    question: StructureQuestion,
    target: String,
    answer: &Value,
    offset: usize,
    index_newer: bool,
) -> Result<StructureAnswer, GraphMiss> {
    let exact = graph_exactness(answer);
    let answer = match question.ask {
        StructureAsk::Callers => {
            if offset > 0 && exact.offset != Some(offset as u64) {
                return Err(GraphFallback::NoPaging.into());
            }
            let (rows, other_uses, returned) = usages_rows(answer);
            StructureAnswer {
                question,
                target,
                rows,
                capped: returned as i64 >= GRAPH_USAGES_LIMIT,
                returned,
                other_uses,
                modules: 0,
                shared_note: None,
                exact,
                index_newer,
            }
        }
        StructureAsk::Impact => {
            let (rows, modules, first) = impact_rows(answer, &question.symbol, &target);
            // A sentence that says it covers all of them is not passed on
            // when the API says it analysed only some.
            let shared_note = first
                .starts_with(&format!("\"{}\" names ", question.symbol))
                .then_some(first)
                .filter(|note| !(exact.matched_truncated && note.contains("covers all of them")));
            StructureAnswer {
                question,
                target,
                rows,
                capped: false,
                returned: 0,
                other_uses: 0,
                modules,
                shared_note,
                exact,
                index_newer,
            }
        }
    };
    // "0 callers" is no answer: the graph may miss calls (through an
    // interface, a callback), which the ordinary search can find.
    if answer.rows.is_empty() {
        return Err(answer.no_rows());
    }
    Ok(answer)
}

/// The line a search answer starts its rows with when the graph holds the
/// symbol but lists no caller of it.
pub(crate) fn no_callers_note(symbol: &str) -> String {
    format!(
        "The code graph lists no callers of `{symbol}`; the rows below are the ordinary search, which can find calls the graph does not record (through an interface, a callback, reflection)."
    )
}

/// A number of levels in words, as the first line says it.
fn levels_in_words(levels: u64) -> String {
    match levels {
        1 => "one".to_string(),
        2 => "two".to_string(),
        3 => "three".to_string(),
        4 => "four".to_string(),
        5 => "five".to_string(),
        6 => "six".to_string(),
        7 => "seven".to_string(),
        8 => "eight".to_string(),
        9 => "nine".to_string(),
        10 => "ten".to_string(),
        other => other.to_string(),
    }
}

impl StructureAnswer {
    fn what(&self) -> String {
        if self.target == self.question.symbol {
            format!("the functions named `{}`", self.question.symbol)
        } else {
            format!("`{}`", self.target)
        }
    }

    /// The target as the notes name it: the id asked for, or the name.
    fn named(&self) -> String {
        format!("`{}`", self.target)
    }

    /// Why an answer with no rows is no answer, with the line the ordinary
    /// search starts its rows with.
    fn no_rows(&self) -> GraphMiss {
        match self.exact.target_state.as_deref() {
            Some("only_other_kinds") => {
                let kinds = if self.exact.target_kinds.is_empty() {
                    "something else".to_string()
                } else {
                    let kinds: Vec<String> = self
                        .exact
                        .target_kinds
                        .iter()
                        .map(|kind| format!("a {kind}"))
                        .collect();
                    kinds.join(" and ")
                };
                GraphMiss {
                    why: GraphFallback::NotAFunction,
                    note: Some(format!(
                        "{} is {kinds}, not a function; the graph lists callers of functions only. The rows below are the ordinary search.",
                        self.named()
                    )),
                }
            }
            Some("found_without_usages") => GraphMiss {
                why: GraphFallback::NoCallers,
                note: Some(format!(
                    "The code graph holds function {} and lists no callers of it; the rows below are the ordinary search.",
                    self.named()
                )),
            },
            _ => GraphMiss {
                why: GraphFallback::NoCallers,
                note: Some(no_callers_note(&self.question.symbol)),
            },
        }
    }

    /// The answer's first line: it came from the code graph, what the set
    /// is, and how many.
    pub(crate) fn headline(&self, shown: usize) -> String {
        let count = self.rows.len();
        let more = if shown < count {
            format!(" ({shown} listed; ask again with limit={count} for all)")
        } else {
            String::new()
        };
        match self.question.ask {
            StructureAsk::Callers => {
                let callers = if count == 1 { "caller" } else { "callers" };
                let lines = "each shown where it is defined (the graph keeps the calling function's line, not the call's)";
                if let Some((total, lower_bound)) = self.exact.total {
                    // The true count and where this page sits in it.
                    let offset = self.exact.offset.unwrap_or(0);
                    let total = if lower_bound {
                        format!("at least {total}")
                    } else {
                        total.to_string()
                    };
                    let page = if self.exact.has_more == Some(true) {
                        let next = offset + self.returned as u64;
                        format!(
                            "; this page holds usages {} to {next} of {total} (calls and other uses); ask again with offset={next} for the next",
                            offset + 1
                        )
                    } else if offset > 0 {
                        format!(
                            "; this page holds usages {} to {} of {total}, the last",
                            offset + 1,
                            offset + self.returned as u64
                        )
                    } else {
                        format!("; {total} usages in all (calls and other uses)")
                    };
                    format!(
                        "From the code graph: {count} {callers} of {}, {lines}{page}{more}.\n",
                        self.what()
                    )
                } else if self.capped {
                    format!(
                        "From the code graph: at least {count} {callers} of {}, {lines} (the graph lists at most {GRAPH_USAGES_LIMIT}; graph(action=\"usages\") reads the same list){more}.\n",
                        self.what()
                    )
                } else {
                    format!(
                        "From the code graph: {count} {callers} of {}, {lines}{more}.\n",
                        self.what()
                    )
                }
            }
            StructureAsk::Impact => {
                let functions = if count == 1 { "function" } else { "functions" };
                let modules = match self.exact.includes_modules {
                    // Modules not walked: no count of them.
                    Some(false) => String::new(),
                    Some(true) => format!(
                        " and {} module-level {}",
                        self.modules,
                        if self.modules == 1 {
                            "caller"
                        } else {
                            "callers"
                        }
                    ),
                    None => format!(
                        " and {} {}",
                        self.modules,
                        if self.modules == 1 {
                            "module"
                        } else {
                            "modules"
                        }
                    ),
                };
                let depth =
                    levels_in_words(self.exact.depth_limit.unwrap_or(GRAPH_IMPACT_DEPTH as u64));
                let lines = if self.rows.iter().any(|row| row.line.is_some()) {
                    ", each shown where it is defined"
                } else {
                    ""
                };
                let cut = if self.exact.cut {
                    " The walk was cut before it finished: the set is incomplete."
                } else {
                    ""
                };
                format!(
                    "From the code graph: changing {} affects {count} {functions}{modules}: its callers and theirs, up to {depth} calls away, by the graph's impact analysis{lines}{more}.{cut}\n",
                    self.what(),
                )
            }
        }
    }

    /// The definitions the name matched, when the API says and there is
    /// more than one, or when it analysed only some of them.
    fn matched_lines(&self) -> String {
        let Some(matched) = &self.exact.matched else {
            return String::new();
        };
        let mut text = String::new();
        if matched.len() > 1 {
            let named: Vec<String> = matched
                .iter()
                .map(|known| match known.start_line {
                    Some(line) => format!("`{}` ({}:{line})", known.id, known.file_path),
                    None => format!("`{}` ({})", known.id, known.file_path),
                })
                .collect();
            text.push_str(&format!(
                "`{}` matches {} definitions: {}.\n",
                self.question.symbol,
                matched.len(),
                named.join(", ")
            ));
        }
        if self.exact.matched_truncated {
            let cap = self.exact.matched_cap.unwrap_or(matched.len() as u64);
            text.push_str(&format!(
                "More functions are named `{}` than the graph takes at once: only the first {cap} were analysed, so the set is incomplete.\n",
                self.question.symbol
            ));
        }
        text
    }

    /// The answer in the shape of a search answer.
    pub(crate) fn render(&self, query: &str, limit: usize, minimal: bool) -> (String, Value) {
        let shown = self.rows.len().min(limit.max(1));
        let mut text = self.headline(shown);
        text.push_str(&self.matched_lines());
        if let Some(note) = &self.shared_note {
            text.push_str(note);
            text.push('\n');
        }
        if self.index_newer {
            text.push_str(
                "The code index is newer than the graph: calls written since the graph was built are not in this answer.\n",
            );
        }
        if self.other_uses > 0 {
            text.push_str(&format!(
                "{} other use(s) of `{}` that are not calls (imports, references): graph(action=\"usages\") lists them.\n",
                self.other_uses, self.question.symbol
            ));
        }
        // Rows say which definition they call when more than one matched.
        let mark_targets = self
            .exact
            .matched
            .as_ref()
            .is_some_and(|matched| matched.len() > 1);
        let mut results = Vec::new();
        for (index, row) in self.rows.iter().take(shown).enumerate() {
            let location = match row.line {
                Some(line) => format!("{}:{line}", row.file_path),
                None => row.file_path.clone(),
            };
            let kind = if row.node_type == "function" {
                String::new()
            } else {
                format!(" [{}]", row.node_type)
            };
            let calls = match (&row.target_id, mark_targets) {
                (Some(target), true) => format!(" (calls `{target}`)"),
                _ => String::new(),
            };
            text.push_str(&format!(
                "{}. {location}  {}{kind}{calls}\n",
                index + 1,
                row.name
            ));
            let mut result = json!({"file_path": row.file_path, "breadcrumb": row.name});
            if let Some(line) = row.line {
                result["start_line"] = Value::from(line);
            }
            if !minimal {
                if let Some(id) = &row.id {
                    result["id"] = Value::from(id.clone());
                }
            }
            if row.node_type != "function" {
                result["node_type"] = Value::from(row.node_type.clone());
            }
            if let Some(target) = &row.target_id {
                result["target_id"] = Value::from(target.clone());
            }
            results.push(result);
        }
        let mut structured = json!({
            "query": query,
            "source": "code_graph",
            "kind": self.question.ask.as_str(),
            "symbol": self.question.symbol,
            "total": self.rows.len(),
            "results": results,
        });
        if self.target != self.question.symbol {
            structured["target"] = Value::from(self.target.clone());
        }
        if self.other_uses > 0 {
            structured["other_uses"] = Value::from(self.other_uses);
        }
        let more_pages = match self.exact.has_more {
            Some(more) => more,
            None => self.capped,
        };
        if more_pages || shown < self.rows.len() {
            structured["has_more"] = Value::Bool(true);
        }
        if let Some((total, lower_bound)) = self.exact.total {
            structured["total_usages"] = Value::from(total);
            if lower_bound {
                structured["total_usages_is_lower_bound"] = Value::Bool(true);
            }
        }
        if self.exact.has_more == Some(true) {
            structured["next_offset"] =
                Value::from(self.exact.offset.unwrap_or(0) + self.returned as u64);
        }
        if let Some(matched) = self.exact.matched.as_ref().filter(|list| list.len() > 1) {
            structured["matched_targets"] = matched
                .iter()
                .map(|known| json!({"id": known.id, "file_path": known.file_path, "start_line": known.start_line}))
                .collect();
        }
        if self.exact.cut {
            structured["incomplete"] = Value::Bool(true);
        }
        if let Some(note) = &self.shared_note {
            structured["shared_name"] = Value::from(note.clone());
        }
        (text, structured)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(symbol: &str, qualifier: Option<&str>) -> StructureQuestion {
        StructureQuestion {
            ask: StructureAsk::Callers,
            symbol: symbol.to_string(),
            qualifier: qualifier.map(str::to_string),
        }
    }

    #[test]
    fn the_graph_is_asked_for_a_name_or_an_id_it_can_address() {
        assert_eq!(
            graph_target(&question("Save", None)),
            Ok("Save".to_string())
        );
        assert_eq!(
            graph_target(&question("Save", Some("store/repo.go"))),
            Ok("store/repo.go::Save".to_string())
        );
        assert_eq!(
            graph_target(&question("Repo.Save", Some("store/repo.go"))),
            Ok("store/repo.go::Repo.Save".to_string())
        );
        assert_eq!(
            graph_target(&question("Save", Some("Repo"))),
            Err(GraphFallback::Ambiguous)
        );
        assert_eq!(
            graph_target(&question("dedup", Some("scope"))),
            Err(GraphFallback::Ambiguous)
        );
    }

    #[test]
    fn usages_rows_keep_each_caller_by_id_and_count_other_edges() {
        let usages = json!({"usages": [
            {"id": "a.go::A.Save", "file_path": "a.go", "name": "Save", "usage_type": "CALLS", "node_type": "function", "line_number": 3},
            {"id": "a.go::B.Save", "file_path": "a.go", "name": "Save", "usage_type": "CALLS", "node_type": "function", "line_number": 9},
            {"id": "a.go::A.Save", "file_path": "a.go", "name": "Save", "usage_type": "CALLS", "node_type": "function", "line_number": 3},
            {"id": "m.go", "file_path": "m.go", "name": "m.go", "usage_type": "CALLS", "node_type": "Module"},
            {"id": "t.go", "file_path": "t.go", "name": "t.go", "usage_type": "IMPORTS", "node_type": "module"},
        ]});
        let (rows, other_uses, returned) = usages_rows(&usages);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].node_type, "module");
        assert_eq!(rows[2].line, None);
        assert_eq!(other_uses, 1);
        assert_eq!(returned, 5);
    }

    /// An impact row is an affected function id; the rows are sorted by
    /// file and name and hold no function that was itself the target: the
    /// id asked for, or, for a bare name, every function of that name.
    #[test]
    fn impact_rows_are_sorted_callers_without_the_target() {
        let answer = json!({
            "affected_functions": ["svc/merge.go::Merge", "b.go::Save", "a.go::Repo.Save",
                                   "a.go::Load", "a.go::Save"],
            "affected_modules": ["svc/merge.go"],
            "recommendations": ["\"Save\" names 2 functions (a.go::Save, b.go::Save); this covers all of them."]
        });
        let (rows, modules, first) = impact_rows(&answer, "Save", "Save");
        let rows: Vec<(&str, &str)> = rows
            .iter()
            .map(|row| (row.file_path.as_str(), row.name.as_str()))
            .collect();
        assert_eq!(rows, vec![("a.go", "Load"), ("svc/merge.go", "Merge")]);
        assert_eq!(modules, 1);
        assert!(first.starts_with("\"Save\" names 2 functions"));
        // One function's id: only that one is the target.
        let (rows, _, _) = impact_rows(&answer, "Save", "a.go::Save");
        let names: Vec<&str> = rows.iter().map(|row| row.id.as_deref().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "a.go::Load",
                "a.go::Repo.Save",
                "b.go::Save",
                "svc/merge.go::Merge"
            ]
        );
    }

    /// Every field the API's newer answers add is read when present, from
    /// the answer or its `data` envelope.
    #[test]
    fn graph_exactness_reads_each_field_when_present() {
        let answer = json!({"data": {
            "total_usages": 120, "total_usages_is_lower_bound": true, "offset": 100,
            "has_more": false,
            "matched_targets": [{"id": "a.go::Save", "file_path": "a.go", "start_line": 4, "node_kind": "function"}],
            "matched_targets_truncated": true, "matched_targets_cap": 20,
            "target_state": "only_other_kinds", "target_kinds": ["type", "constant"],
            "analysis": {"mode": "modify", "includes_modules": false, "depth_limit": 3, "depth_walked": 2, "cut": true},
            "affected_function_details": [{"id": "b.go::Load", "file_path": "b.go", "start_line": 9, "node_kind": "function"}],
        }});
        let exact = graph_exactness(&answer);
        assert_eq!(exact.total, Some((120, true)));
        assert_eq!(exact.offset, Some(100));
        assert_eq!(exact.has_more, Some(false));
        assert_eq!(
            exact.matched,
            Some(vec![MatchedTarget {
                id: "a.go::Save".to_string(),
                file_path: "a.go".to_string(),
                start_line: Some(4),
            }])
        );
        assert!(exact.matched_truncated);
        assert_eq!(exact.matched_cap, Some(20));
        assert_eq!(exact.target_state.as_deref(), Some("only_other_kinds"));
        assert_eq!(exact.target_kinds, vec!["type", "constant"]);
        assert_eq!(exact.includes_modules, Some(false));
        assert_eq!(exact.depth_limit, Some(3));
        assert!(exact.cut);
        assert_eq!(
            exact.details.get("b.go::Load"),
            Some(&("b.go".to_string(), Some(9)))
        );
    }

    /// An answer without them reads as nothing added.
    #[test]
    fn graph_exactness_is_nothing_when_absent() {
        let answer = json!({"total_count": 1, "usages": [], "affected_functions": [],
                            "affected_modules": [], "recommendations": []});
        assert_eq!(graph_exactness(&answer), GraphExactness::default());
    }
}
