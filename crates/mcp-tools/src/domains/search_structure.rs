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

use mcp_client::stage_timings::record_stage;
use mcp_client::{ContextStreamClient, GraphImpactParams};
use mcp_types::Error;
use serde_json::{json, Value};
use std::collections::HashMap;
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
    /// Edges into the target that are no call (imports, references).
    pub(crate) other_uses: usize,
    /// For impact: modules affected beside the functions.
    pub(crate) modules: usize,
    /// The API's own sentence when a name is shared by several functions.
    pub(crate) shared_note: Option<String>,
}

/// Why the graph did not answer, as a measurement reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphFallback {
    UnknownSymbol,
    /// The graph holds the name but lists no call into it.
    NoCallers,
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
            Self::Ambiguous => "ambiguous",
            Self::Stale => "stale",
            Self::Error => "error",
            Self::Timeout => "timeout",
        }
    }
}

/// The target the graph is asked for: the bare name, or, when the question
/// writes the graph's id (`path/to/file.go::Name`), that id. A qualifier the
/// graph cannot address (`Type.method`, `module::name`) is no target: one
/// merged set of every function of that name must not be answered for it.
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
/// id; the other edges counted.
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
        };
        // One row per caller: by its id, else by where and what it is.
        let known = rows.iter().any(|known| match (&known.id, &row.id) {
            (Some(a), Some(b)) => a == b,
            _ => {
                known.file_path == row.file_path && known.name == row.name && known.line == row.line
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
/// without the functions that were the target: the id asked for, or, for a
/// bare name, every function of that name (the API answers for all of
/// them, and a walk holds each target).
pub(crate) fn impact_rows(
    impact: &Value,
    symbol: &str,
    target: &str,
) -> (Vec<GraphRow>, usize, String) {
    let impact = payload(impact);
    let is_target = |id: &str| {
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
            GraphRow {
                id: Some(id.to_string()),
                file_path: file_path.to_string(),
                line: None,
                name: name.to_string(),
                node_type: "function".to_string(),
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

fn graph_status_cache() -> &'static Mutex<HashMap<Uuid, (Instant, bool)>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<Uuid, (Instant, bool)>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether the project's graph is built and current, as the `graph` tool
/// reads it (its build status and node count). Read at most once a minute
/// per project.
async fn graph_is_current(client: &ContextStreamClient, project_id: Uuid) -> Result<bool, Error> {
    if let Some((at, current)) = graph_status_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&project_id).copied())
    {
        if at.elapsed() < GRAPH_STATUS_TTL {
            return Ok(current);
        }
    }
    let status = client.graph_status(Some(project_id)).await?;
    let current = crate::domains::graph::graph_not_ready(&status).is_none();
    if let Ok(mut cache) = graph_status_cache().lock() {
        cache.insert(project_id, (Instant::now(), current));
    }
    Ok(current)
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
/// once a minute). `Err` says why the graph does not answer.
pub(crate) async fn answer_structure_question(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Uuid,
    question: StructureQuestion,
) -> Result<StructureAnswer, GraphFallback> {
    record_stage("graph_billed", Value::from(0));
    let target = graph_target(&question)?;
    // Sent from here on; dropped by the wait, it may have been charged.
    record_stage("graph_billed", Value::from("unknown"));
    let read = async {
        match question.ask {
            StructureAsk::Callers => {
                client
                    .graph_usages(
                        &target,
                        "function",
                        Some(project_id),
                        Some(GRAPH_USAGES_LIMIT),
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
    let (current, answer) = tokio::join!(graph_is_current(client, project_id), read);
    record_stage("graph_billed", billed(&answer));
    if !current.map_err(|_| GraphFallback::Error)? {
        return Err(GraphFallback::Stale);
    }
    let answer = answer.map_err(|error| fallback_of(&error))?;
    let answer = match question.ask {
        StructureAsk::Callers => {
            let (rows, other_uses, returned) = usages_rows(&answer);
            StructureAnswer {
                question,
                target,
                rows,
                capped: returned as i64 >= GRAPH_USAGES_LIMIT,
                other_uses,
                modules: 0,
                shared_note: None,
            }
        }
        StructureAsk::Impact => {
            let (rows, modules, first) = impact_rows(&answer, &question.symbol, &target);
            let shared_note = first
                .starts_with(&format!("\"{}\" names ", question.symbol))
                .then_some(first);
            StructureAnswer {
                question,
                target,
                rows,
                capped: false,
                other_uses: 0,
                modules,
                shared_note,
            }
        }
    };
    // "0 callers" is no answer: the graph may miss calls (through an
    // interface, a callback), which the ordinary search can find.
    if answer.rows.is_empty() {
        return Err(GraphFallback::NoCallers);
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

impl StructureAnswer {
    fn what(&self) -> String {
        if self.target == self.question.symbol {
            format!("the functions named `{}`", self.question.symbol)
        } else {
            format!("`{}`", self.target)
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
                if self.capped {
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
                let modules = if self.modules == 1 {
                    "module"
                } else {
                    "modules"
                };
                format!(
                    "From the code graph: changing {} affects {count} {functions} and {} {modules}: its callers and theirs, up to three calls away, by the graph's impact analysis{more}.\n",
                    self.what(),
                    self.modules
                )
            }
        }
    }

    /// The answer in the shape of a search answer.
    pub(crate) fn render(&self, query: &str, limit: usize, minimal: bool) -> (String, Value) {
        let shown = self.rows.len().min(limit.max(1));
        let mut text = self.headline(shown);
        if let Some(note) = &self.shared_note {
            text.push_str(note);
            text.push('\n');
        }
        if self.other_uses > 0 {
            text.push_str(&format!(
                "{} other use(s) of `{}` that are not calls (imports, references): graph(action=\"usages\") lists them.\n",
                self.other_uses, self.question.symbol
            ));
        }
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
            text.push_str(&format!("{}. {location}  {}{kind}\n", index + 1, row.name));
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
        if self.capped || shown < self.rows.len() {
            structured["has_more"] = Value::Bool(true);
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
}
