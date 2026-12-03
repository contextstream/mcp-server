//! Structure questions about a named symbol, answered from the code graph.
//!
//! "Who calls X", "callers of X", "where is X called", "what breaks if I
//! change X", "what depends on X": the code graph knows the functions that
//! call X exactly, and a ranked search can only guess at them. When `auto`
//! is given such a question (recognised by its form in
//! [`crate::domains::search_query_kind::structure_question`]), the answer
//! is the graph's: one row per calling function, in the shape of any search
//! row. It costs two API requests, side by side: the graph's usages of the
//! symbol and one literal scan of the index for it.
//!
//! Lines: the graph's line for a function can be one line early (the API's
//! fix is not released yet), so no line of the answer is the graph's. A row
//! is at the first line inside the calling function that holds the symbol,
//! read from the literal scan with its true number; a line belongs to the
//! calling function that starts last before it in the same file.
//!
//! The graph answers only what it can answer for sure; otherwise the
//! ordinary search answers, and says nothing of the graph:
//! - the graph does not hold the symbol (the API answers 404), or did not
//!   answer in time;
//! - the symbol is defined in more than one file and the question gives no
//!   way to choose (`Type.method` or `path::symbol` can);
//! - the graph is behind the index: a calling function whose file holds no
//!   use of the symbol in the index, or, when the graph names no caller, a
//!   use of the symbol in the index.

use mcp_client::{ContextStreamClient, RequestOptions};
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;

pub(crate) use crate::domains::search_query_kind::{
    structure_question, StructureAsk, StructureQuestion,
};

/// How long the graph read and the literal scan may each take.
const STRUCTURE_REQUEST_TIMEOUT: Duration = Duration::from_millis(900);
/// Most lines asked of the literal scan.
const MAX_SCAN_LINES: usize = 200;

/// One calling function, at the line of its first use of the symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphRow {
    pub(crate) file_path: String,
    /// The line's true number, from the index.
    pub(crate) line: i64,
    /// The calling function.
    pub(crate) function: String,
    /// The text of the line.
    pub(crate) text: String,
}

/// The graph's answer to a structure question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StructureAnswer {
    pub(crate) question: StructureQuestion,
    /// One row per calling function, in the graph's order.
    pub(crate) rows: Vec<GraphRow>,
}

/// Why the graph did not answer, for the call's stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphFallback {
    /// The graph does not hold the symbol, or did not answer.
    NoAnswer,
    /// More than one symbol of that name and no way to choose.
    Ambiguous,
    /// The graph is behind the index.
    Stale,
}

impl GraphFallback {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NoAnswer => "no_answer",
            Self::Ambiguous => "ambiguous",
            Self::Stale => "stale",
        }
    }
}

/// The answer's payload, with or without the API's `data` envelope.
fn payload(answer: &Value) -> &Value {
    answer
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(answer)
}

struct Caller {
    file_path: String,
    name: String,
    /// The graph's line for the function: used to tell callers of one file
    /// apart, never shown.
    line: Option<i64>,
}

fn callers_of(usages: &Value) -> Vec<Caller> {
    let mut callers: Vec<Caller> = Vec::new();
    for usage in payload(usages)
        .get("usages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let is_function = usage
            .get("node_type")
            .and_then(Value::as_str)
            .is_none_or(|kind| kind.eq_ignore_ascii_case("function"));
        let (Some(file_path), Some(name)) = (
            usage.get("file_path").and_then(Value::as_str),
            usage.get("name").and_then(Value::as_str),
        ) else {
            continue;
        };
        if !is_function || file_path.is_empty() || name.is_empty() {
            continue;
        }
        if callers
            .iter()
            .any(|known| known.file_path == file_path && known.name == name)
        {
            continue;
        }
        callers.push(Caller {
            file_path: file_path.to_string(),
            name: name.to_string(),
            line: usage.get("line_number").and_then(Value::as_i64),
        });
    }
    callers
}

fn is_comment(text: &str) -> bool {
    let line = text.trim_start();
    ["//", "#", "*", "/*", "--", "\"\"\"", "'''"]
        .iter()
        .any(|comment| line.starts_with(comment))
}

/// Whether a line defines the symbol: `func X(`, `fn X(`, `def X(`,
/// `function X(`, `class X`, a Go method `func (r *Receiver) X(`.
fn defines(text: &str, symbol: &str) -> bool {
    let line = text.trim_start();
    let Some(at) = line.find(symbol) else {
        return false;
    };
    let before = line[..at].trim_end();
    ["func", "fn", "def", "function", "class", "sub"]
        .iter()
        .any(|keyword| {
            before == *keyword
                || before.ends_with(&format!(" {keyword}"))
                || (*keyword == "func" && before.starts_with("func (") && before.ends_with(')'))
        })
}

/// One line of the literal scan: file, true line, text.
type ScanLine = (String, i64, String);

fn scan_lines(symbol: &str, scan: &Value) -> Vec<ScanLine> {
    let mut lines: Vec<ScanLine> = payload(scan)
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|row| {
            let file_path = row.get("file_path").and_then(Value::as_str)?;
            let line = row.get("start_line").and_then(Value::as_i64)?;
            let text = row
                .get("content")
                .or_else(|| row.get("snippet"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .lines()
                .find(|text| text.contains(symbol))
                .unwrap_or_default()
                .trim()
                .chars()
                .take(140)
                .collect::<String>();
            (line > 0).then(|| (file_path.to_string(), line, text))
        })
        .collect();
    lines.sort();
    lines.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    lines
}

/// The graph's answer, or why there is none: one row per calling function
/// at its first use of the symbol in the index. `question` says whether the
/// question can choose between two definitions of the name.
pub(crate) fn structure_rows(
    question: &StructureQuestion,
    usages: &Value,
    scan: &Value,
) -> Result<Vec<GraphRow>, GraphFallback> {
    let symbol = question.symbol.as_str();
    let lines = scan_lines(symbol, scan);
    // More than one definition: the question must say which.
    let mut defined_in: Vec<&ScanLine> = lines
        .iter()
        .filter(|(_, _, text)| !is_comment(text) && defines(text, symbol))
        .collect();
    let files = |defined: &[&ScanLine]| {
        let mut files: Vec<&str> = defined.iter().map(|line| line.0.as_str()).collect();
        files.sort_unstable();
        files.dedup();
        files.len()
    };
    if files(&defined_in) > 1 {
        let Some(qualifier) = question.qualifier.as_deref() else {
            return Err(GraphFallback::Ambiguous);
        };
        let last = qualifier
            .rsplit(['.', ':'])
            .next()
            .unwrap_or(qualifier)
            .to_lowercase();
        defined_in.retain(|(file_path, _, text)| {
            text.to_lowercase().contains(&last) || file_path.to_lowercase().contains(&last)
        });
        if files(&defined_in) != 1 {
            return Err(GraphFallback::Ambiguous);
        }
    }
    let uses: Vec<&ScanLine> = lines
        .iter()
        .filter(|(_, _, text)| !is_comment(text) && !defines(text, symbol))
        .collect();
    let callers = callers_of(usages);
    if callers.is_empty() {
        // No caller in the graph while the index holds a use: the graph is
        // behind. Neither: there is no caller to show, and the search says
        // what it finds.
        return Err(if uses.is_empty() {
            GraphFallback::NoAnswer
        } else {
            GraphFallback::Stale
        });
    }
    let mut rows = Vec::new();
    for (index, caller) in callers.iter().enumerate() {
        let Some(start) = caller.line else {
            return Err(GraphFallback::Stale);
        };
        // The lines of this file from this caller's start up to the next
        // caller that starts after it in the same file.
        let next_start = callers
            .iter()
            .enumerate()
            .filter(|(other, known)| {
                *other != index && known.file_path == caller.file_path && known.line > Some(start)
            })
            .filter_map(|(_, known)| known.line)
            .min();
        let first = uses.iter().find(|(file_path, line, _)| {
            file_path == &caller.file_path
                && *line >= start
                && next_start.is_none_or(|next| *line < next)
        });
        // A calling function with no use of the symbol in the index: the
        // graph is behind the code.
        let Some((file_path, line, text)) = first else {
            return Err(GraphFallback::Stale);
        };
        rows.push(GraphRow {
            file_path: file_path.clone(),
            line: *line,
            function: caller.name.clone(),
            text: text.clone(),
        });
    }
    Ok(rows)
}

/// Ask the graph who calls the question's symbol, and the index for the
/// lines that hold it, side by side: two API requests. `Err` says why the
/// graph does not answer; the search then answers as it always did.
pub(crate) async fn answer_structure_question(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Uuid,
    question: StructureQuestion,
) -> Result<StructureAnswer, GraphFallback> {
    let options = RequestOptions {
        workspace_id,
        timeout: Some(STRUCTURE_REQUEST_TIMEOUT),
        retries: Some(0),
        ..Default::default()
    };
    let usages_body = json!({
        "target_id": question.symbol,
        "target_type": "function",
        "project_id": project_id.to_string(),
        "workspace_id": workspace_id,
    });
    let scan_body = json!({
        "query": question.symbol,
        "search_type": "keyword",
        "filters": {},
        "limit": MAX_SCAN_LINES,
        "include_content": true,
        // This project's own code only.
        "linked": false,
        "workspace_id": workspace_id,
        "project_id": project_id,
    });
    let (usages, scan) = tokio::join!(
        tokio::time::timeout(
            STRUCTURE_REQUEST_TIMEOUT,
            client.post_with_options::<Value, _>("/graph/usages", usages_body, options.clone()),
        ),
        tokio::time::timeout(
            STRUCTURE_REQUEST_TIMEOUT,
            client.post_with_options::<Value, _>("/search/exhaustive", scan_body, options.clone()),
        ),
    );
    let usages = usages
        .map_err(|_| GraphFallback::NoAnswer)?
        .map_err(|_| GraphFallback::NoAnswer)?;
    // Without the index no line can be confirmed.
    let scan = scan
        .map_err(|_| GraphFallback::NoAnswer)?
        .map_err(|_| GraphFallback::NoAnswer)?;
    let rows = structure_rows(&question, &usages, &scan)?;
    Ok(StructureAnswer { question, rows })
}

impl StructureAnswer {
    /// The answer's first line: it came from the code graph, and how many
    /// functions; how many are listed when not all are.
    pub(crate) fn headline(&self, shown: usize) -> String {
        let symbol = &self.question.symbol;
        let count = self.rows.len();
        let functions = if count == 1 { "function" } else { "functions" };
        let listed = if shown < count {
            format!(" ({shown} listed)")
        } else {
            String::new()
        };
        match self.question.ask {
            StructureAsk::Callers => {
                let verb = if count == 1 { "calls" } else { "call" };
                format!("From the code graph: {count} {functions} {verb} `{symbol}`{listed}.\n")
            }
            StructureAsk::Impact => format!(
                "From the code graph: changing `{symbol}` affects {count} {functions}, its direct callers{listed}.\n"
            ),
        }
    }

    /// The answer in the shape of a search answer: the text, and the
    /// structured answer with `results`. `minimal` rows carry no text.
    pub(crate) fn render(&self, query: &str, limit: usize, minimal: bool) -> (String, Value) {
        let shown = self.rows.len().min(limit.max(1));
        let mut text = self.headline(shown);
        let mut results = Vec::new();
        for (index, row) in self.rows.iter().take(shown).enumerate() {
            text.push_str(&format!(
                "{}. {}:{}  in {}\n",
                index + 1,
                row.file_path,
                row.line,
                row.function
            ));
            let mut result = json!({
                "file_path": row.file_path,
                "start_line": row.line,
                "breadcrumb": row.function,
            });
            if !minimal && !row.text.is_empty() {
                text.push_str(&format!("   {}\n", row.text));
                result["snippet"] = Value::from(row.text.clone());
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
        if shown < self.rows.len() {
            structured["has_more"] = Value::Bool(true);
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

    fn usage(path: &str, name: &str, line: i64) -> Value {
        json!({"id": format!("{path}::{name}"), "name": name, "file_path": path,
               "line_number": line, "node_type": "function", "usage_type": "CALLS"})
    }

    fn scanned(path: &str, line: i64, text: &str) -> Value {
        json!({"file_path": path, "start_line": line, "content": text})
    }

    #[test]
    fn a_row_is_a_calling_function_at_its_first_use_in_the_index() {
        let usages = json!({"data": {"usages": [
            usage("svc/merge.go", "Merge", 99),
            usage("svc/merge.go", "retryMerge", 139),
            usage("web/pull.go", "MergePost", 20),
            // The same function named twice is one caller.
            usage("web/pull.go", "MergePost", 20),
            // Not a function.
            json!({"name": "pull", "file_path": "web/pull.go", "node_type": "module"}),
        ]}});
        let scan = json!({"results": [
            // Its definition and a comment about it are not uses.
            scanned("svc/check.go", 11, "// CheckMergeable reports whether a pull can merge."),
            scanned("svc/check.go", 12, "func CheckMergeable(ctx context.Context) error {"),
            // Two uses in one function, one in the next function of the file.
            scanned("svc/merge.go", 104, "\tif err := CheckMergeable(ctx); err != nil {"),
            scanned("svc/merge.go", 121, "\treturn CheckMergeable(ctx)"),
            scanned("svc/merge.go", 150, "\terr = CheckMergeable(ctx)"),
            scanned("web/pull.go", 44, "\tif CheckMergeable(ctx) != nil {"),
        ]});
        let rows = structure_rows(&question("CheckMergeable", None), &usages, &scan).unwrap();
        let places: Vec<(&str, i64, &str)> = rows
            .iter()
            .map(|row| (row.file_path.as_str(), row.line, row.function.as_str()))
            .collect();
        assert_eq!(
            places,
            [
                ("svc/merge.go", 104, "Merge"),
                ("svc/merge.go", 150, "retryMerge"),
                ("web/pull.go", 44, "MergePost"),
            ]
        );
        assert_eq!(rows[0].text, "if err := CheckMergeable(ctx); err != nil {");
    }

    #[test]
    fn the_graph_answers_only_what_it_can_answer_for_sure() {
        let usages = json!({"usages": [usage("svc/merge.go", "Merge", 99)]});
        let two_definitions = json!({"results": [
            scanned("svc/check.go", 12, "func CheckMergeable(ctx context.Context) error {"),
            scanned("svc/model.go", 30, "func (p *Pull) CheckMergeable() error {"),
            scanned("svc/merge.go", 104, "\tCheckMergeable(ctx)"),
        ]});
        assert_eq!(
            structure_rows(&question("CheckMergeable", None), &usages, &two_definitions),
            Err(GraphFallback::Ambiguous)
        );
        // `Pull.CheckMergeable` chooses the method.
        assert!(structure_rows(
            &question("CheckMergeable", Some("Pull")),
            &usages,
            &two_definitions
        )
        .is_ok());
        // A calling function whose file holds no use: the graph is behind.
        let behind = json!({"results": [
            scanned("svc/check.go", 12, "func CheckMergeable(ctx context.Context) error {"),
        ]});
        assert_eq!(
            structure_rows(&question("CheckMergeable", None), &usages, &behind),
            Err(GraphFallback::Stale)
        );
        // No caller in the graph while the index holds a use.
        let used = json!({"results": [scanned("svc/merge.go", 104, "\tCheckMergeable(ctx)")]});
        assert_eq!(
            structure_rows(
                &question("CheckMergeable", None),
                &json!({"usages": []}),
                &used
            ),
            Err(GraphFallback::Stale)
        );
    }

    #[test]
    fn the_answer_reads_as_a_search_answer_from_the_code_graph() {
        let answer = StructureAnswer {
            question: StructureQuestion {
                ask: StructureAsk::Impact,
                symbol: "CheckMergeable".to_string(),
                qualifier: None,
            },
            rows: vec![
                GraphRow {
                    file_path: "svc/merge.go".to_string(),
                    line: 104,
                    function: "Merge".to_string(),
                    text: "if err := CheckMergeable(ctx); err != nil {".to_string(),
                },
                GraphRow {
                    file_path: "api/pull.go".to_string(),
                    line: 8,
                    function: "apiMerge".to_string(),
                    text: "return CheckMergeable(ctx)".to_string(),
                },
            ],
        };
        let (text, structured) = answer.render("what breaks if I change CheckMergeable", 1, false);
        assert!(text.starts_with(
            "From the code graph: changing `CheckMergeable` affects 2 functions, its direct callers (1 listed).\n"
        ));
        assert!(text.contains(
            "1. svc/merge.go:104  in Merge\n   if err := CheckMergeable(ctx); err != nil {\n"
        ));
        assert_eq!(structured["kind"], "impact");
        assert_eq!(structured["total"], 2);
        assert_eq!(structured["has_more"], true);
        assert_eq!(structured["results"][0]["start_line"], 104);
        let (_, minimal) = answer.render("x", 5, true);
        assert!(minimal["results"][0].get("snippet").is_none());
    }
}
