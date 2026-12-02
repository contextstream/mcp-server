//! Structure questions about a named symbol, answered from the code graph.
//!
//! "Who calls X", "where is X used", "what depends on X", "what breaks if I
//! change X": the code graph knows the functions that call X exactly, and a
//! ranked search can only guess at them. When `auto` is given such a
//! question, the graph's callers are the first group of the answer, each at
//! the line of its call, and the ordinary ranked rows follow.
//!
//! The question is recognised conservatively: one of a small set of
//! phrasings around one identifier that is written like code. When the graph
//! does not know the symbol, or does not answer in time, the search answers
//! as it always did and says nothing.
//!
//! Lines: the graph gives each calling function's own line, which for some
//! functions is one line early. A row's line is therefore the line of the
//! call itself, read from the index: one literal scan for the symbol gives
//! every line that holds it with its true number, and a line belongs to the
//! calling function that starts last before it in the same file. A caller
//! with no such line keeps the graph's line and says so.

use mcp_client::{ContextStreamClient, RequestOptions};
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;

/// How long the graph read and the literal scan may each take.
const STRUCTURE_REQUEST_TIMEOUT: Duration = Duration::from_millis(900);
/// Most lines asked of the literal scan, and most rows shown.
const MAX_SCAN_LINES: usize = 200;
pub(crate) const MAX_GRAPH_ROWS: usize = 40;

/// What a structure question asks about its symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StructureAsk {
    /// Who calls it, where it is used.
    Callers,
    /// What depends on it, what breaks if it changes.
    Impact,
}

impl StructureAsk {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Callers => "callers",
            Self::Impact => "impact",
        }
    }
}

/// A structure question about one named symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StructureQuestion {
    pub(crate) ask: StructureAsk,
    pub(crate) symbol: String,
}

/// The phrasings recognised: what comes before the symbol, what comes after
/// it, and what is asked. Lowercase; the symbol keeps its own case.
const PHRASINGS: &[(&str, &str, StructureAsk)] = &[
    ("who calls ", "", StructureAsk::Callers),
    ("what calls ", "", StructureAsk::Callers),
    ("who uses ", "", StructureAsk::Callers),
    ("what uses ", "", StructureAsk::Callers),
    ("callers of ", "", StructureAsk::Callers),
    ("usages of ", "", StructureAsk::Callers),
    ("find callers of ", "", StructureAsk::Callers),
    ("where do we call ", "", StructureAsk::Callers),
    ("where is ", " called", StructureAsk::Callers),
    ("where is ", " used", StructureAsk::Callers),
    ("where is ", " called from", StructureAsk::Callers),
    ("what depends on ", "", StructureAsk::Impact),
    ("what breaks if i change ", "", StructureAsk::Impact),
    ("what breaks if we change ", "", StructureAsk::Impact),
    ("what breaks if ", " changes", StructureAsk::Impact),
    ("what would break if i change ", "", StructureAsk::Impact),
    ("what would break if i changed ", "", StructureAsk::Impact),
    ("what is affected by changing ", "", StructureAsk::Impact),
    ("impact of changing ", "", StructureAsk::Impact),
];

/// A name written like code: an identifier with a capital inside it, an
/// underscore or a digit (`CheckPullMergeable`, `processAvatarImage`,
/// `parse_config`). A plain word (`upload`, `Login`) is not taken for a
/// symbol: "who calls support" is a question for people.
fn written_like_code(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if name.len() < 3 || !(first.is_alphabetic() || first == '_') {
        return false;
    }
    if !name.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
        return false;
    }
    name.chars()
        .skip(1)
        .any(|ch| ch.is_uppercase() || ch == '_' || ch.is_ascii_digit())
}

/// The structure question a query asks, if it is one: one of the phrasings
/// around a single symbol, which may be written in backticks or with `()`.
pub(crate) fn structure_question(query: &str) -> Option<StructureQuestion> {
    let trimmed = query.trim().trim_end_matches(['?', '.']).trim();
    let lower = trimmed.to_lowercase();
    PHRASINGS.iter().find_map(|(before, after, ask)| {
        if !lower.starts_with(before) || !lower.ends_with(after) {
            return None;
        }
        // The phrasings are ASCII, so the same byte offsets hold in `trimmed`.
        let end = trimmed.len().checked_sub(after.len())?;
        let symbol = trimmed
            .get(before.len()..end)?
            .trim()
            .trim_matches('`')
            .trim_end_matches("()");
        written_like_code(symbol).then(|| StructureQuestion {
            ask: *ask,
            symbol: symbol.to_string(),
        })
    })
}

/// One calling function, at the line of its call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphRow {
    pub(crate) file_path: String,
    pub(crate) line: Option<i64>,
    /// The calling function.
    pub(crate) function: String,
    /// The line is the call's own, read from the index. Otherwise it is the
    /// graph's line for the calling function.
    pub(crate) line_from_index: bool,
    /// The text of the line, when the index gave it.
    pub(crate) text: String,
}

/// The graph's answer to a structure question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StructureAnswer {
    pub(crate) question: StructureQuestion,
    /// How many calling functions the graph knows.
    pub(crate) callers: usize,
    pub(crate) rows: Vec<GraphRow>,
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

/// Whether a line that holds the symbol is its definition or a comment
/// rather than a use of it.
fn defines_or_comments(text: &str, symbol: &str) -> bool {
    let line = text.trim_start();
    if ["//", "#", "*", "/*", "--", "\"\"\"", "'''"]
        .iter()
        .any(|comment| line.starts_with(comment))
    {
        return true;
    }
    let Some(at) = line.find(symbol) else {
        return false;
    };
    let before = line[..at].trim_end();
    // `func X(`, `fn X(`, `def X(`, `function X(`, `class X`, and a Go
    // method `func (r *Receiver) X(`.
    ["func", "fn", "def", "function", "class", "sub"]
        .iter()
        .any(|keyword| {
            before == *keyword
                || before.ends_with(&format!(" {keyword}"))
                || (*keyword == "func" && before.starts_with("func (") && before.ends_with(')'))
        })
}

/// The rows of an answer, in the graph's order of callers: every line of
/// the literal scan that uses the symbol inside that calling function, or,
/// for a caller the scan gave no line for, the graph's line for it. Also
/// says how many calling functions the graph named.
pub(crate) fn structure_rows(symbol: &str, usages: &Value, scan: &Value) -> (usize, Vec<GraphRow>) {
    let callers = callers_of(usages);
    let mut lines: Vec<(String, i64, String)> = payload(scan)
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
            (line > 0 && !defines_or_comments(&text, symbol))
                .then(|| (file_path.to_string(), line, text))
        })
        .collect();
    lines.sort();
    lines.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

    let mut rows = Vec::new();
    for (index, caller) in callers.iter().enumerate() {
        let Some(start) = caller.line else {
            rows.push(GraphRow {
                file_path: caller.file_path.clone(),
                line: None,
                function: caller.name.clone(),
                line_from_index: false,
                text: String::new(),
            });
            continue;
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
        let mine: Vec<&(String, i64, String)> = lines
            .iter()
            .filter(|(file_path, line, _)| {
                file_path == &caller.file_path
                    && *line >= start
                    && next_start.is_none_or(|next| *line < next)
            })
            .collect();
        if mine.is_empty() {
            rows.push(GraphRow {
                file_path: caller.file_path.clone(),
                line: Some(start),
                function: caller.name.clone(),
                line_from_index: false,
                text: String::new(),
            });
        }
        for (file_path, line, text) in mine {
            rows.push(GraphRow {
                file_path: file_path.clone(),
                line: Some(*line),
                function: caller.name.clone(),
                line_from_index: true,
                text: text.clone(),
            });
        }
    }
    rows.truncate(MAX_GRAPH_ROWS);
    (callers.len(), rows)
}

/// Ask the graph who calls the question's symbol, and the index for the
/// lines that hold it, side by side. `None` when the graph does not know the
/// symbol or did not answer: the search then answers as it always did.
pub(crate) async fn answer_structure_question(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    project_id: Uuid,
    question: StructureQuestion,
) -> Option<StructureAnswer> {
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
    let usages = usages.ok()?.ok()?;
    // Without the scan the graph's own lines still answer.
    let scan = scan.ok().and_then(Result::ok).unwrap_or(Value::Null);
    let (callers, rows) = structure_rows(&question.symbol, &usages, &scan);
    (!rows.is_empty()).then_some(StructureAnswer {
        question,
        callers,
        rows,
    })
}

impl StructureAnswer {
    /// The answer's first lines, before the ranked rows.
    pub(crate) fn text(&self) -> String {
        let symbol = &self.question.symbol;
        let count = self.callers;
        let functions = if count == 1 { "function" } else { "functions" };
        let mut text = match self.question.ask {
            StructureAsk::Callers => {
                format!("[GRAPH] {count} {functions} call `{symbol}` (code graph):\n")
            }
            StructureAsk::Impact => format!(
                "[GRAPH] Changing `{symbol}` affects its direct callers, {count} {functions} (code graph):\n"
            ),
        };
        for row in &self.rows {
            let location = match row.line {
                Some(line) => format!("{}:{line}", row.file_path),
                None => row.file_path.clone(),
            };
            let note = if row.line_from_index {
                ""
            } else {
                "  (the function's line in the graph)"
            };
            if row.text.is_empty() {
                text.push_str(&format!("  {location}  in {}{note}\n", row.function));
            } else {
                text.push_str(&format!(
                    "  {location}  in {}  {}{note}\n",
                    row.function, row.text
                ));
            }
        }
        if self.question.ask == StructureAsk::Impact {
            text.push_str(&format!(
                "These are the direct callers only. What they reach in turn: graph(action=\"impact\", target_type=\"function\", target_id=\"{symbol}\").\n"
            ));
        }
        text
    }

    /// The answer as structured data: `graph_results`.
    pub(crate) fn structured(&self) -> Value {
        json!({
            "source": "code_graph",
            "kind": self.question.ask.as_str(),
            "symbol": self.question.symbol,
            "callers": self.callers,
            "rows": self.rows.iter().map(|row| json!({
                "file_path": row.file_path,
                "start_line": row.line,
                "function": row.function,
                "line_from": if row.line_from_index { "index" } else { "graph" },
                "snippet": row.text,
            })).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(query: &str) -> Option<(StructureAsk, String)> {
        structure_question(query).map(|question| (question.ask, question.symbol))
    }

    #[test]
    fn a_structure_question_is_a_known_phrasing_around_one_symbol() {
        for (query, ask, symbol) in [
            (
                "who calls CheckPullMergeable",
                StructureAsk::Callers,
                "CheckPullMergeable",
            ),
            (
                "Who calls getPullWorkingLockKey?",
                StructureAsk::Callers,
                "getPullWorkingLockKey",
            ),
            (
                "what calls `parse_config`",
                StructureAsk::Callers,
                "parse_config",
            ),
            (
                "callers of handleUpload()",
                StructureAsk::Callers,
                "handleUpload",
            ),
            (
                "where is IsUserMergeWhitelisted used?",
                StructureAsk::Callers,
                "IsUserMergeWhitelisted",
            ),
            (
                "where is sha256_hex called",
                StructureAsk::Callers,
                "sha256_hex",
            ),
            (
                "what breaks if I change CheckPullMergeable",
                StructureAsk::Impact,
                "CheckPullMergeable",
            ),
            (
                "what breaks if processAvatarImage changes",
                StructureAsk::Impact,
                "processAvatarImage",
            ),
            (
                "what depends on SetRepoDefaultBranch?",
                StructureAsk::Impact,
                "SetRepoDefaultBranch",
            ),
            (
                "impact of changing ComputeBlobHash",
                StructureAsk::Impact,
                "ComputeBlobHash",
            ),
        ] {
            assert_eq!(asked(query), Some((ask, symbol.to_string())), "{query}");
        }
    }

    #[test]
    fn a_question_that_is_not_about_one_symbol_is_left_to_the_search() {
        for query in [
            // A plain word is not taken for a symbol.
            "who calls support",
            "what depends on billing",
            "where is the upload limit used",
            // Several words where the symbol should be.
            "who calls the merge check in pulls",
            "what breaks if I change the retry budget",
            // No known phrasing.
            "CheckPullMergeable",
            "how does CheckPullMergeable work",
            "explain who calls CheckPullMergeable and why",
            "who calls",
            "",
        ] {
            assert_eq!(asked(query), None, "{query}");
        }
    }

    fn usage(path: &str, name: &str, line: i64) -> Value {
        json!({"id": format!("{path}::{name}"), "name": name, "file_path": path,
               "line_number": line, "node_type": "function", "usage_type": "CALLS"})
    }

    fn scanned(path: &str, line: i64, text: &str) -> Value {
        json!({"file_path": path, "start_line": line, "content": text})
    }

    fn places(rows: &[GraphRow]) -> Vec<(String, Option<i64>, String, bool)> {
        rows.iter()
            .map(|row| {
                (
                    row.file_path.clone(),
                    row.line,
                    row.function.clone(),
                    row.line_from_index,
                )
            })
            .collect()
    }

    #[test]
    fn a_callers_row_is_the_line_of_its_call() {
        let usages = json!({"data": {"usages": [
            usage("svc/merge.go", "Merge", 99),
            usage("svc/merge.go", "retryMerge", 139),
            usage("web/pull.go", "MergePost", 20),
            // The same function named twice is one caller.
            usage("web/pull.go", "MergePost", 20),
            usage("api/pull.go", "apiMerge", 7),
            // Not a function.
            json!({"name": "pull", "file_path": "web/pull.go", "node_type": "module"}),
        ]}});
        let scan = json!({"results": [
            // Its definition and a comment about it are not calls.
            scanned("svc/check.go", 11, "// CheckMergeable reports whether a pull can merge."),
            scanned("svc/check.go", 12, "func CheckMergeable(ctx context.Context) error {"),
            scanned("svc/model.go", 30, "func (p *Pull) CheckMergeable() error {"),
            // Two calls in one function, one in the next function of the file.
            scanned("svc/merge.go", 104, "\tif err := CheckMergeable(ctx); err != nil {"),
            scanned("svc/merge.go", 121, "\treturn CheckMergeable(ctx)"),
            scanned("svc/merge.go", 150, "\terr = CheckMergeable(ctx)"),
            // A line above every caller of its file belongs to none of them.
            scanned("web/pull.go", 5, "var check = CheckMergeable"),
            scanned("web/pull.go", 44, "\tif CheckMergeable(ctx) != nil {"),
        ]});
        let (callers, rows) = structure_rows("CheckMergeable", &usages, &scan);
        assert_eq!(callers, 4);
        assert_eq!(
            places(&rows),
            vec![
                (
                    "svc/merge.go".to_string(),
                    Some(104),
                    "Merge".to_string(),
                    true
                ),
                (
                    "svc/merge.go".to_string(),
                    Some(121),
                    "Merge".to_string(),
                    true
                ),
                (
                    "svc/merge.go".to_string(),
                    Some(150),
                    "retryMerge".to_string(),
                    true
                ),
                (
                    "web/pull.go".to_string(),
                    Some(44),
                    "MergePost".to_string(),
                    true
                ),
                // The scan gave no line for this caller: the graph's line.
                (
                    "api/pull.go".to_string(),
                    Some(7),
                    "apiMerge".to_string(),
                    false
                ),
            ]
        );
        assert_eq!(rows[0].text, "if err := CheckMergeable(ctx); err != nil {");
    }

    #[test]
    fn without_the_scan_the_graphs_own_lines_answer_and_no_caller_is_no_answer() {
        let usages = json!({"usages": [usage("svc/merge.go", "Merge", 99)]});
        let (callers, rows) = structure_rows("CheckMergeable", &usages, &Value::Null);
        assert_eq!(callers, 1);
        assert_eq!(
            places(&rows),
            vec![(
                "svc/merge.go".to_string(),
                Some(99),
                "Merge".to_string(),
                false
            )]
        );
        let (callers, rows) =
            structure_rows("CheckMergeable", &json!({"usages": []}), &Value::Null);
        assert_eq!((callers, rows.len()), (0, 0));
    }

    #[test]
    fn the_answer_reads_as_a_labelled_group_of_rows() {
        let answer = StructureAnswer {
            question: StructureQuestion {
                ask: StructureAsk::Impact,
                symbol: "CheckMergeable".to_string(),
            },
            callers: 2,
            rows: vec![
                GraphRow {
                    file_path: "svc/merge.go".to_string(),
                    line: Some(104),
                    function: "Merge".to_string(),
                    line_from_index: true,
                    text: "if err := CheckMergeable(ctx); err != nil {".to_string(),
                },
                GraphRow {
                    file_path: "api/pull.go".to_string(),
                    line: Some(7),
                    function: "apiMerge".to_string(),
                    line_from_index: false,
                    text: String::new(),
                },
            ],
        };
        let text = answer.text();
        assert!(text.starts_with(
            "[GRAPH] Changing `CheckMergeable` affects its direct callers, 2 functions (code graph):\n"
        ));
        assert!(text.contains(
            "  svc/merge.go:104  in Merge  if err := CheckMergeable(ctx); err != nil {\n"
        ));
        assert!(text.contains("  api/pull.go:7  in apiMerge  (the function's line in the graph)\n"));
        assert!(text.contains("graph(action=\"impact\""));
        let structured = answer.structured();
        assert_eq!(structured["kind"], "impact");
        assert_eq!(structured["callers"], 2);
        assert_eq!(structured["rows"][0]["line_from"], "index");
        assert_eq!(structured["rows"][1]["line_from"], "graph");
        assert_eq!(structured["rows"][0]["start_line"], 104);
    }
}
