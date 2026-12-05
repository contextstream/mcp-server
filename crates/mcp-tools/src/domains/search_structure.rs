//! "Who calls X", asked of `search`, answered from the code graph.
//!
//! A question that asks by its form who calls one function, the function
//! written as code ([`structure_question`]), is answered by the graph's
//! usages endpoint in the shape of a search answer: each caller with its
//! id, its file and the line where the caller is defined (the graph keeps
//! no line for the call itself), and the definitions it calls when the
//! name has several.
//!
//! The graph answers only what it can say for sure
//! ([`callers_page`]): the function is there and the page holds a call
//! (`found_with_usages`), every field the answer rests on is present, the
//! rows are in the order the endpoint pages by and start at the offset
//! asked. A function that is there with nothing using it
//! (`found_without_usages`) is one sentence before the ordinary search.
//! Anything else is the ordinary search, as if the graph had not been
//! asked.
//!
//! One usages request, sent once (no retry), and the graph's build status
//! read once (no retry) at most once a minute per caller and project; no
//! request at all while the caller's status read within the minute says
//! the graph is not current or could not be read, or for a name the graph
//! cannot address. The two are sent together and neither waits for the
//! other: a status that is not current, and a request that fails, each end
//! the wait at once. A status read the question stops waiting for is not
//! dropped: it finishes by its own deadline and is kept (left alone, it
//! runs no session refresh), and a question that finds it on its way waits
//! for it before sending anything, and sends nothing when too little of
//! its wait is left.
//! `graph_billed` records `0` when no request was sent and `possible` when
//! one was (the client cannot see whether the API charged it).
//!
//! "What breaks if I change X", asked by the same parser
//! ([`structure_question`], [`Asked::Impact`]), is answered by the graph's
//! impact analysis in the same way, under the same status rules and wait
//! ([`answer_impact_question`]): X's direct callers (the analysis of a
//! signature change), each at the line where it is defined, the matched
//! definition, and one line on what the walk did (direct callers only,
//! functions only, and whether it stopped with callers of callers left
//! out). A set the graph cut, a graph that is not current, a name it does
//! not hold as a function and an answer that is not certain are never
//! given as the answer: the ordinary search answers, after one line that
//! says why.

use futures::future::BoxFuture;
use mcp_client::stage_timings::record_stage;
use mcp_client::ContextStreamClient;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use uuid::Uuid;

/// What every graph answer says it covers.
pub(crate) const GRAPH_SCOPE: &str = "this project's indexed graph only";

/// How long a graph status read is kept for one caller and project.
const GRAPH_STATUS_TTL: Duration = Duration::from_secs(60);

/// The most graph status reads kept; past it, the oldest go first.
const GRAPH_STATUS_KEPT: usize = 10_000;

/// The least of its wait a question that waited for another question's
/// status read must have left to send its usages request: a request sent
/// with less could not answer in time, and it would be charged.
const LEAST_TIME_FOR_USAGES: Duration = Duration::from_millis(200);

/// The order the usages endpoint pages by. The other graph backend answers
/// in no order, the first page only: its answers are not used.
const PAGED_ORDER: &str = "file_path,line,id";

/// What `line_number` must be for a row to be shown at it.
const CALLER_DEFINITION_LINE: &str = "user_definition_start";

/// What a row's `start_line` is, said in the structured half too: a client
/// may show the model that half only.
const START_LINE_IS: &str = "the line where the caller is defined, not the line of the call";

/// The most matched definitions an answer lists beside its rows.
pub(crate) const MATCHED_LISTED_MAX: usize = 10;

/// What a structure question asks of the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// Who calls the function: the graph's usages.
    Callers,
    /// What changing the function breaks: the graph's impact analysis.
    Impact,
}

impl Asked {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Callers => "callers",
            Self::Impact => "impact",
        }
    }
}

/// A callers or impact question about one function written as code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StructureQuestion {
    /// Who calls it, or what changing it breaks.
    pub(crate) asked: Asked,
    /// What the graph is asked for: the function's name, or its graph id
    /// (`path/to/file.go::Name`).
    pub(crate) target: String,
    /// The target is a graph id: it names one function.
    pub(crate) by_id: bool,
    /// False for a member written without its file (`Type.method`,
    /// `a::b`): the graph cannot be asked for one function by it.
    pub(crate) addressable: bool,
}

/// The phrasings of a callers question: what comes before the name and
/// what comes after it. "Uses", "used" and "usages of" are not asked of
/// the graph: they are said of files, settings and dependencies as much as
/// of functions.
const CALLERS_PHRASINGS: &[(&str, &str)] = &[
    ("who calls ", ""),
    ("what calls ", ""),
    ("callers of ", ""),
    ("find callers of ", ""),
    ("where is ", " called"),
    ("where is ", " called from"),
    ("where do we call ", ""),
];

/// The phrasings of an impact question. The name must be written as code
/// as in a callers question; "depends on" is asked here because the
/// answer says it is about functions, and a name the graph holds as no
/// function is the ordinary search, said in one line.
const IMPACT_PHRASINGS: &[(&str, &str)] = &[
    ("what breaks if i change ", ""),
    ("what breaks if we change ", ""),
    ("what would break if i change ", ""),
    ("what would break if we change ", ""),
    ("what breaks if i change the signature of ", ""),
    ("what would break if i change the signature of ", ""),
    ("what breaks if i modify ", ""),
    ("what would break if i modify ", ""),
    ("what breaks if ", " changes"),
    ("what would break if ", " changed"),
    ("what does changing ", " break"),
    ("what depends on ", ""),
    ("who depends on ", ""),
    ("impact of changing ", ""),
    ("the impact of changing ", ""),
    ("what is the impact of changing ", ""),
    ("what's the impact of changing ", ""),
    ("impact of modifying ", ""),
    ("what is affected by changing ", ""),
    ("what is affected if i change ", ""),
];

fn is_identifier(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
        && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
}

/// A relative path to a file, as the graph's ids begin (`store/repo.go`).
fn is_file_path(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    path.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    }) && ends_in_file_extension(file)
}

/// A last dot followed by one to five letters or digits: a file name.
fn ends_in_file_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && (1..=5).contains(&extension.chars().count())
            && extension.chars().all(char::is_alphanumeric)
    })
}

/// The function a callers question names, when it is written as code: the
/// graph's id of one function (`path/to/file.go::Name`,
/// `path/to/file.go::Type.method`, whatever the name's letters), or a bare
/// name with `()`, an identifier with an underscore or a capital inside
/// it, `Type.method` or `a::b`. A bare name is never a file name (a last
/// dot and one to five letters or digits, unless `()` follows) or a name
/// in capitals only; never a path without `::`, or words.
fn written_as_code(written: &str, asked: Asked) -> Option<StructureQuestion> {
    let written = written
        .strip_prefix('`')
        .and_then(|inner| inner.strip_suffix('`'))
        .unwrap_or(written);
    let (name, called) = match written.strip_suffix("()") {
        Some(name) => (name, true),
        None => (written, false),
    };
    let (path, member) = match name.rsplit_once("::") {
        Some((path, member)) => (Some(path), member),
        None => (None, name),
    };
    let segments: Vec<&str> = member.split('.').collect();
    let last = segments.last()?;
    if segments.len() > 2 || !segments.iter().all(|segment| is_identifier(segment)) {
        return None;
    }
    let question = |by_id: bool, addressable: bool| StructureQuestion {
        asked,
        target: name.to_string(),
        by_id,
        addressable,
    };
    // After a file's path, the name is the graph's id of one function:
    // code, whatever its letters (`repo.go::Repo.Save`, `route.ts::GET`).
    if path.is_some_and(is_file_path) {
        return Some(question(true, true));
    }
    if (!called && ends_in_file_extension(name)) || !last.chars().any(char::is_lowercase) {
        return None;
    }
    match path {
        Some(path) => path
            .split("::")
            .all(is_identifier)
            .then(|| question(false, false)),
        None if segments.len() == 2 => Some(question(false, false)),
        None => (called || last.contains('_') || last.chars().skip(1).any(char::is_uppercase))
            .then(|| question(false, true)),
    }
}

/// The callers or impact question a query asks by its whole form, if it is
/// one.
pub(crate) fn structure_question(query: &str) -> Option<StructureQuestion> {
    let asked = query.trim().trim_end_matches(['?', '.']).trim_end();
    let mut phrasings = CALLERS_PHRASINGS
        .iter()
        .map(|phrasing| (Asked::Callers, phrasing))
        .chain(
            IMPACT_PHRASINGS
                .iter()
                .map(|phrasing| (Asked::Impact, phrasing)),
        );
    phrasings.find_map(|(kind, (before, after))| {
        let rest = asked.get(before.len()..)?;
        let cut = rest.len().checked_sub(after.len())?;
        if !asked.get(..before.len())?.eq_ignore_ascii_case(before)
            || !rest.get(cut..)?.eq_ignore_ascii_case(after)
        {
            return None;
        }
        written_as_code(rest.get(..cut)?, kind)
    })
}

/// Why the graph gave no answer, as a measurement reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphFallback {
    /// The question names a member without its file.
    Unaddressable,
    /// The graph's status says it is being built, or older than the code
    /// index.
    Stale,
    /// The graph's status could not be read: the read failed, or did not
    /// answer in time.
    StatusUnread,
    Error,
    Timeout,
    /// `found_without_usages`: the function is there and nothing uses it.
    NoCallers,
    /// A page past the first with no call on it and no row after it: the
    /// graph lists no more callers.
    End,
    /// The answer does not say for sure who calls the function.
    NotCertain,
    /// A path of the answer is not in the session's checkout.
    LocalPaths,
    /// Not even one row fits the answer's size limit whole.
    DoesNotFit,
    /// The folder the session's checkout is indexed from is not known: the
    /// graph is not asked.
    RootUnknown,
    /// The checkout has edits the index has not seen: the graph is not
    /// asked.
    LocalEdits,
    /// The request asks for what a graph answer does not hold (a mode, a
    /// format, content, a filter): the graph is not asked.
    RequestShape,
    /// The session has no project of its own: none bound, none in the
    /// connection's headers. The graph is not asked.
    NoSessionProject,
    /// The request names another workspace than the session's.
    OtherWorkspace,
    /// The scope step corrected what the request named.
    ScopeCorrected,
    /// The search goes to a local twin of the project.
    LocalTwin,
    /// The request names another project than the session's.
    OtherProject,
    /// The search goes to another project first.
    SearchedElsewhere,
    /// The session's checkout is another project's.
    CheckoutProject,
    /// The answer came from the rendered-result cache, which holds
    /// ordinary answers only: the graph is not asked.
    Cached,
    /// An impact question about a name the graph holds as no function:
    /// nothing has it (404), or only something else does.
    UnknownTarget,
    /// An impact question about a name more functions share than the
    /// analysis covers.
    TooManyDefinitions,
}

impl GraphFallback {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unaddressable => "unaddressable",
            Self::Stale => "stale",
            Self::StatusUnread => "status_unread",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::NoCallers => "no_callers",
            Self::End => "end",
            Self::NotCertain => "not_certain",
            Self::LocalPaths => "local_paths",
            Self::DoesNotFit => "does_not_fit",
            Self::RootUnknown => "root_unknown",
            Self::LocalEdits => "local_edits",
            Self::RequestShape => "request_shape",
            Self::NoSessionProject => "no_session_project",
            Self::OtherWorkspace => "other_workspace",
            Self::ScopeCorrected => "scope_corrected",
            Self::LocalTwin => "local_twin",
            Self::OtherProject => "other_project",
            Self::SearchedElsewhere => "searched_elsewhere",
            Self::CheckoutProject => "checkout_project",
            Self::Cached => "cached",
            Self::UnknownTarget => "unknown_target",
            Self::TooManyDefinitions => "too_many_definitions",
        }
    }
}

/// The graph gave no answer: why, and what its page says for sure instead
/// of an answer, if anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GraphMiss {
    pub(crate) why: GraphFallback,
    /// What the graph's page says for sure: the function has no callers,
    /// the page holds other uses and more rows follow, or the graph lists
    /// no more callers.
    pub(crate) note: Option<String>,
    /// The paths the note rests on: every matched definition's file, and
    /// the file its id names. The note is said only when each of them is
    /// in the session's checkout.
    pub(crate) note_paths: Vec<String>,
}

impl From<GraphFallback> for GraphMiss {
    fn from(why: GraphFallback) -> Self {
        Self {
            why,
            note: None,
            note_paths: Vec::new(),
        }
    }
}

/// What an ordinary answer says when the graph is not current for the
/// project and a page was asked for by its offset.
const NOT_CURRENT: &str = "The code graph is not current for this project.";

impl GraphMiss {
    /// The one sentence the ordinary answer says of the graph after this
    /// miss, if any, for a question that asked for the page at `offset`.
    /// Three different facts have three different texts:
    ///
    /// - What the graph's page says for sure (`note`) is said on any page:
    ///   no callers at all; a page of other uses with rows after it (the
    ///   one sentence that says to ask again); and the end, the graph
    ///   lists no more callers.
    /// - A graph whose status says it is not current is said to be that,
    ///   whether it was asked or not, with nothing about a page.
    /// - A graph that gave nothing the tool could use (a failed or late
    ///   request, an answer that is not certain or does not fit, a status
    ///   that could not be read, a path the checkout hides), or that was
    ///   not asked because the checkout's indexed root is not known or the
    ///   checkout has edits the index has not seen, is said to have given
    ///   no answer, which is not the end of the callers. The sentence names
    ///   no path, and what the page says is not said when a path it rests
    ///   on is hidden.
    ///
    /// The last two are said only past the first page, so that the rows
    /// of the ordinary search are not read as the continuation asked for.
    /// Nothing is said of a question the graph cannot be asked.
    pub(crate) fn said(self, offset: usize) -> Option<String> {
        let no_answer = || {
            (offset > 0).then(|| {
                format!(
                    "No code graph answer at offset {offset}; this does not mean there are no more callers."
                )
            })
        };
        match self.why {
            // Not a question the graph is asked, for this request or this
            // session: nothing is said of it.
            GraphFallback::Unaddressable
            | GraphFallback::RequestShape
            | GraphFallback::NoSessionProject
            | GraphFallback::OtherWorkspace
            | GraphFallback::ScopeCorrected
            | GraphFallback::LocalTwin
            | GraphFallback::OtherProject
            | GraphFallback::SearchedElsewhere
            | GraphFallback::CheckoutProject
            | GraphFallback::Cached => None,
            GraphFallback::Stale => (offset > 0).then(|| NOT_CURRENT.to_string()),
            GraphFallback::StatusUnread
            | GraphFallback::LocalPaths
            | GraphFallback::RootUnknown
            | GraphFallback::LocalEdits => no_answer(),
            _ => self.note.or_else(no_answer),
        }
    }

    /// The one sentence the ordinary answer says of the graph after this
    /// miss, for `question` asked for the page at `offset`: a callers
    /// question as [`Self::said`] says it; an impact question the graph was
    /// asked, or could not be asked for a reason of its own, always, on any
    /// page, in one line that says why the graph gave no answer (what its
    /// answer says for sure when that is all it says: the function has no
    /// caller, or no more rows follow). A line names no path, so a miss on
    /// a path the checkout hides says only that. A question this request
    /// or session does not ask of the graph says nothing of it.
    pub(crate) fn said_for(self, question: &StructureQuestion, offset: usize) -> Option<String> {
        match question.asked {
            Asked::Callers => self.said(offset),
            Asked::Impact => self.said_of_impact(&question.target),
        }
    }

    fn said_of_impact(self, target: &str) -> Option<String> {
        use GraphFallback::*;
        if let (NoCallers | End, Some(note)) = (self.why, self.note.as_ref()) {
            return Some(note.clone());
        }
        let why = match self.why {
            RequestShape | NoSessionProject | OtherWorkspace | ScopeCorrected | LocalTwin
            | OtherProject | SearchedElsewhere | CheckoutProject | Cached => return None,
            Unaddressable => format!(
                "`{target}` names a member without its file; ask with its graph id (`path/to/file::{target}`)"
            ),
            Stale => "the graph is older than the code index, or being rebuilt".to_string(),
            StatusUnread => "the graph's build status could not be read in time".to_string(),
            Error => "the graph request failed".to_string(),
            Timeout => "the graph did not answer in time".to_string(),
            UnknownTarget => format!("the graph holds no function `{target}`"),
            TooManyDefinitions => format!(
                "`{target}` names more functions than the graph's analysis covers; ask with one of their ids (`path/to/file::{target}`)"
            ),
            LocalPaths => "a path in the graph's answer is not in this checkout".to_string(),
            DoesNotFit => "the graph's answer does not fit the size limit".to_string(),
            RootUnknown => "the folder this checkout is indexed from is not known".to_string(),
            LocalEdits => "this checkout has edits the index has not seen".to_string(),
            NotCertain | NoCallers | End => {
                "the graph's answer does not say for sure what the change reaches".to_string()
            }
        };
        Some(format!("No code graph answer for `{target}`: {why}."))
    }
}

/// The file an id names: the part before `::`, or the whole id of a file.
fn id_path(id: &str) -> &str {
    id.split_once("::").map_or(id, |(path, _)| path)
}

/// Every path the matched definitions name: their files and their ids'.
fn definition_paths(matched: &[Definition]) -> Vec<String> {
    matched
        .iter()
        .flat_map(|known| [known.file_path.clone(), id_path(&known.id).to_string()])
        .collect()
}

/// A definition the target matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Definition {
    pub(crate) id: String,
    pub(crate) file_path: String,
    pub(crate) line: Option<i64>,
}

/// A caller: one row of the API's page whose relationship is a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Caller {
    pub(crate) id: String,
    pub(crate) file_path: String,
    /// The line where the caller is defined, when the graph has it.
    pub(crate) line: Option<i64>,
    pub(crate) name: String,
    pub(crate) node_type: String,
    /// The matched definitions it calls.
    pub(crate) target_ids: Vec<String>,
    /// Where the row is in the API's page.
    pub(crate) page_index: usize,
}

/// One page of the callers of a function, as the graph says them for sure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallersPage {
    /// The name or id asked for.
    pub(crate) target: String,
    pub(crate) matched: Vec<Definition>,
    pub(crate) callers: Vec<Caller>,
    /// The API row the page starts at.
    pub(crate) offset: usize,
    /// The rows of the API's page: calls and other uses.
    pub(crate) returned: usize,
    /// The usages in all pages, calls and other uses.
    pub(crate) total: u64,
    pub(crate) lower_bound: bool,
    pub(crate) has_more: bool,
}

/// The answer's payload, with or without the API's `data` envelope.
fn payload(answer: &Value) -> &Value {
    answer
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(answer)
}

fn named(matched: &[Definition], target: &str) -> String {
    match matched {
        [one] => format!("`{}`", one.id),
        many => format!("the {} functions named `{target}`", many.len()),
    }
}

/// The callers a usages answer holds for sure, or why it holds none.
/// `None` inside the error is an answer that is not certain: a field it
/// rests on is missing or says otherwise.
pub(crate) fn callers_page(
    question: &StructureQuestion,
    answer: &Value,
    offset: usize,
) -> Result<CallersPage, GraphMiss> {
    read_callers_page(question, payload(answer), offset)
        .unwrap_or_else(|| Err(GraphFallback::NotCertain.into()))
}

fn read_callers_page(
    question: &StructureQuestion,
    answer: &Value,
    offset: usize,
) -> Option<Result<CallersPage, GraphMiss>> {
    let text = |key: &str| answer.get(key).and_then(Value::as_str);
    let flag = |key: &str| answer.get(key).and_then(Value::as_bool);
    let non_empty = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let matched: Vec<Definition> = answer
        .get("matched_targets")?
        .as_array()?
        .iter()
        .map(|definition| {
            Some(Definition {
                id: non_empty(definition, "id")?,
                file_path: non_empty(definition, "file_path")?,
                line: definition.get("start_line").and_then(Value::as_i64),
            })
        })
        .collect::<Option<_>>()?;
    let match_kind = if question.by_id { "id" } else { "name" };
    let total = answer.get("total_usages")?.as_u64()?;
    let lower_bound = flag("total_usages_is_lower_bound")?;
    let has_more = flag("has_more")?;
    let usages = answer.get("usages")?.as_array()?;
    if text("order")? != PAGED_ORDER
        || answer.get("offset")?.as_u64()? != offset as u64
        || text("line_number_refers_to")? != CALLER_DEFINITION_LINE
        || flag("matched_targets_truncated")?
        || flag("definitions_read_truncated")?
        || text("match_kind")? != match_kind
        || matched.is_empty()
        || (question.by_id && (matched.len() != 1 || matched[0].id != question.target))
    {
        return None;
    }
    match text("target_state")? {
        "found_without_usages" if offset == 0 && usages.is_empty() && total == 0 => {
            let (it, them) = match matched.len() {
                1 => ("the function", "it"),
                _ => ("", "them"),
            };
            return Some(Err(GraphMiss {
                why: GraphFallback::NoCallers,
                note: Some(format!(
                    "The code graph holds {it}{}{} and lists no callers of {them} ({GRAPH_SCOPE}).",
                    if it.is_empty() { "" } else { " " },
                    named(&matched, &question.target)
                )),
                note_paths: definition_paths(&matched),
            }));
        }
        "found_with_usages" => {}
        _ => return None,
    }
    let mut callers: Vec<Caller> = Vec::new();
    for (page_index, usage) in usages.iter().enumerate() {
        if !usage
            .get("usage_type")?
            .as_str()?
            .eq_ignore_ascii_case("calls")
        {
            continue;
        }
        let mut target_ids: Vec<String> = match usage.get("target_ids") {
            Some(ids) => ids
                .as_array()?
                .iter()
                .map(|id| id.as_str().map(str::to_string))
                .collect::<Option<_>>()?,
            None => vec![non_empty(usage, "target_id")?],
        };
        target_ids.sort();
        let caller = Caller {
            id: non_empty(usage, "id")?,
            file_path: non_empty(usage, "file_path")?,
            line: usage.get("line_number").and_then(Value::as_i64),
            name: non_empty(usage, "name")?,
            node_type: usage.get("node_type")?.as_str()?.to_ascii_lowercase(),
            target_ids,
            page_index,
        };
        // Every caller calls a definition the answer lists, and is one row
        // as the API keys its rows: id, relationship, file and line.
        let known = |id: &String| matched.iter().any(|definition| &definition.id == id);
        if caller.target_ids.is_empty()
            || !caller.target_ids.iter().all(known)
            || callers.iter().any(|other| {
                other.id == caller.id
                    && other.file_path == caller.file_path
                    && other.line == caller.line
            })
        {
            return None;
        }
        callers.push(caller);
    }
    if callers.is_empty() {
        let named = named(&matched, &question.target);
        let (first, last) = (offset + 1, offset + usages.len());
        let (why, note) = if !usages.is_empty() && has_more {
            // A page of other uses with more rows after it: said, so that
            // the callers after it can be reached.
            (
                GraphFallback::NotCertain,
                Some(format!(
                    "The code graph's usage rows {first} to {last} of {named} are other uses, not calls ({GRAPH_SCOPE}); ask again with offset={last} for the next rows."
                )),
            )
        } else if offset > 0 && !has_more && !lower_bound && last as u64 >= total {
            // The end: a page past the first with no call on it and no row
            // after it, of a total that is exact. Said plainly, so that
            // the page is not asked for again.
            let rows = match usages.len() {
                0 => format!(
                    "it has {total} usage row{} (calls and other uses) in all",
                    if total == 1 { "" } else { "s" }
                ),
                1 => format!("usage row {first} is another use, not a call, and is the last"),
                _ => format!(
                    "usage rows {first} to {last} are other uses, not calls, and are the last"
                ),
            };
            (
                GraphFallback::End,
                Some(format!(
                    "The code graph lists no more callers of {named} after usage row {offset}: {rows} ({GRAPH_SCOPE})."
                )),
            )
        } else {
            (GraphFallback::NotCertain, None)
        };
        return Some(Err(GraphMiss {
            why,
            note,
            note_paths: definition_paths(&matched),
        }));
    }
    Some(Ok(CallersPage {
        target: question.target.clone(),
        matched,
        callers,
        offset,
        returned: usages.len(),
        total,
        lower_bound,
        has_more,
    }))
}

/// What a read of a project's graph status said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphStatus {
    /// The graph is built and not older than the code index.
    Current,
    /// The graph is being built, or is older than the code index.
    NotCurrent,
    /// The read failed, or did not answer in time.
    Unread,
}

impl GraphStatus {
    /// Why a question is not answered from a graph with this status.
    fn miss(self) -> Option<GraphFallback> {
        match self {
            Self::Current => None,
            Self::NotCurrent => Some(GraphFallback::Stale),
            Self::Unread => Some(GraphFallback::StatusUnread),
        }
    }
}

/// Whose status read it is: a fingerprint of the credential the read is
/// sent with (never the credential itself), and the project. What one
/// caller's read said is never used for another caller's question.
type StatusKey = (Option<[u8; 32]>, Uuid);

/// A status read: on its way since then (what it finds is sent on the
/// channel), or what it said, and when.
#[derive(Clone)]
enum StatusRead {
    Pending(Instant, watch::Receiver<Option<GraphStatus>>),
    Done(Instant, GraphStatus),
}

impl StatusRead {
    fn at(&self) -> Instant {
        match self {
            Self::Pending(at, _) | Self::Done(at, _) => *at,
        }
    }

    /// Within the minute and, when on its way, still running: a read
    /// whose question stopped before it finished sends nothing.
    fn live(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.at()) < GRAPH_STATUS_TTL
            && match self {
                Self::Pending(_, said) => said.has_changed().is_ok(),
                Self::Done(..) => true,
            }
    }
}

type StatusReads = HashMap<StatusKey, StatusRead>;

/// Every caller's status reads, each kept for a minute, at most
/// [`GRAPH_STATUS_KEPT`] of them.
fn status_reads() -> MutexGuard<'static, StatusReads> {
    static READS: OnceLock<Mutex<StatusReads>> = OnceLock::new();
    READS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Removes every read among `reads` older than a minute, and every read on
/// its way that stopped before it found anything.
fn forget_old(reads: &mut StatusReads) {
    let now = Instant::now();
    reads.retain(|_, read| read.live(now));
}

/// The read of `key` within the minute among `reads`, if there is one.
/// Every read older than that is removed first.
fn read_within_the_minute(reads: &mut StatusReads, key: &StatusKey) -> Option<StatusRead> {
    forget_old(reads);
    reads.get(key).cloned()
}

/// Keeps `read` as the read of `key` among `reads`: every read older than
/// a minute is removed first, and at most [`GRAPH_STATUS_KEPT`] are kept,
/// the oldest going first.
fn keep(reads: &mut StatusReads, key: StatusKey, read: StatusRead) {
    forget_old(reads);
    reads.remove(&key);
    while reads.len() >= GRAPH_STATUS_KEPT {
        let Some(oldest) = reads
            .iter()
            .min_by_key(|(_, read)| read.at())
            .map(|(key, _)| *key)
        else {
            break;
        };
        reads.remove(&oldest);
    }
    reads.insert(key, read);
}

/// Makes every status read of the project older than a minute.
#[cfg(test)]
pub(crate) fn age_graph_status(project_id: Uuid) {
    let old = Instant::now() - GRAPH_STATUS_TTL - Duration::from_secs(1);
    for (key, read) in status_reads().iter_mut() {
        if key.1 == project_id {
            match read {
                StatusRead::Pending(at, _) | StatusRead::Done(at, _) => *at = old,
            }
        }
    }
}

/// What a question knows of the graph's status, or how it learns it.
enum StatusNow {
    /// What the caller's read within the minute said.
    Known(GraphStatus),
    /// Another question's read, on its way: what it finds comes on the
    /// channel.
    OnItsWay(watch::Receiver<Option<GraphStatus>>),
    /// A read this question starts. It reads the status by the question's
    /// deadline, keeps what it found for the caller and the project, and
    /// sends it to the questions waiting for it. The question tells it, on
    /// the channel, when it stops waiting for it and leaves it alone.
    Started(BoxFuture<'static, GraphStatus>, watch::Sender<bool>),
}

/// The status of the graph of `key` for a question to be answered by
/// `until`: the caller's read within the minute, the read on its way, or a
/// read started now. One read at a time per caller and project.
fn status_now(
    client: &ContextStreamClient,
    key: StatusKey,
    until: tokio::time::Instant,
) -> StatusNow {
    let mut reads = status_reads();
    match read_within_the_minute(&mut reads, &key) {
        Some(StatusRead::Done(_, status)) => return StatusNow::Known(status),
        Some(StatusRead::Pending(_, said)) => return StatusNow::OnItsWay(said),
        None => {}
    }
    let (send, said) = watch::channel(None);
    keep(&mut reads, key, StatusRead::Pending(Instant::now(), said));
    drop(reads);
    let (left_alone, alone) = watch::channel(false);
    let client = client.clone();
    let read = Box::pin(async move {
        let status = read_graph_status(&client, key.1, until, alone).await;
        keep(
            &mut status_reads(),
            key,
            StatusRead::Done(Instant::now(), status),
        );
        let _ = send.send(Some(status));
        status
    });
    StatusNow::Started(read, left_alone)
}

/// What the read on its way finds, if it finds it by `until`; `Unread`
/// when it does not, or stops first.
async fn status_by(
    mut said: watch::Receiver<Option<GraphStatus>>,
    until: tokio::time::Instant,
) -> GraphStatus {
    match tokio::time::timeout_at(until, said.wait_for(Option::is_some)).await {
        Ok(Ok(found)) => found.unwrap_or(GraphStatus::Unread),
        _ => GraphStatus::Unread,
    }
}

/// One read of the project's graph status, by `until`: built and not
/// older than the code index, or not. One request, no retry; a credential
/// the API refuses (401) gets the client's session refresh and, when that
/// succeeds, one more request, but only while the question that started
/// the read still waits for it: a read left `alone` (it is set when the
/// question stops waiting) runs no refresh, and stops one it was running.
/// A read that fails, is refused or does not answer in time is `Unread`,
/// kept for the minute as one that says "not current" is, so no usages
/// request is sent on the strength of a status nobody read.
async fn read_graph_status(
    client: &ContextStreamClient,
    project_id: Uuid,
    until: tokio::time::Instant,
    mut alone: watch::Receiver<bool>,
) -> GraphStatus {
    let read = async {
        let first = client.graph_status_once(project_id).await;
        let refused = matches!(first, Err(mcp_types::Error::Http { status: 401, .. }));
        let left = *alone.borrow();
        if !refused || left {
            return first;
        }
        let refreshed = tokio::select! {
            biased;
            Ok(_) = alone.wait_for(|left| *left) => false,
            refreshed = client.refresh_session() => refreshed,
        };
        if refreshed {
            return client.graph_status_once(project_id).await;
        }
        first
    };
    match tokio::time::timeout_at(until, read).await {
        Ok(Ok(status)) => {
            let current = crate::domains::graph::graph_not_ready(&status).is_none()
                && payload(&status)
                    .get("index_newer_than_graph")
                    .and_then(Value::as_bool)
                    != Some(true);
            if current {
                GraphStatus::Current
            } else {
                GraphStatus::NotCurrent
            }
        }
        Ok(Err(_)) | Err(_) => GraphStatus::Unread,
    }
}

/// The answer of a graph request that had to answer in time; a failed
/// request is what `failed` says of its error.
fn arrived<E>(
    page: Result<Result<Value, E>, tokio::time::error::Elapsed>,
    failed: fn(&E) -> GraphFallback,
) -> Result<Value, GraphMiss> {
    match page {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(error)) => Err(failed(&error).into()),
        Err(_) => Err(GraphFallback::Timeout.into()),
    }
}

/// What a failed usages request says: nothing but that it failed.
fn usages_failed(_: &mcp_types::Error) -> GraphFallback {
    GraphFallback::Error
}

/// What a failed impact request says: the API's 404 for a name nothing in
/// the project's graph has is a name the graph does not hold; anything
/// else failed.
fn impact_failed(error: &mcp_types::Error) -> GraphFallback {
    if crate::domains::graph::error_says_target_not_in_graph(error) {
        GraphFallback::UnknownTarget
    } else {
        GraphFallback::Error
    }
}

/// Ask the graph who calls the function: one usages request, sent once,
/// and the graph's status when the caller did not read it within the
/// minute, both within `wait`. `offset` is the API row the page starts at.
///
/// A status the caller read within the minute decides alone: nothing is
/// sent unless it says the graph is current. A read on its way (another
/// question's) is waited for, and the request is sent only if it says
/// "current" and at least [`LEAST_TIME_FOR_USAGES`] of the wait is left.
/// Otherwise the status is read beside the usages request, so that a
/// current graph answers in one round trip, and neither waits for the
/// other: a status that does not say "current" ends the wait at once and
/// the request is dropped; a request that fails ends it at once and the
/// status read finishes on its own, by its deadline, and is kept, so the
/// next question knows. Left alone, it runs no session refresh.
pub(crate) async fn answer_structure_question(
    client: &ContextStreamClient,
    project_id: Uuid,
    question: &StructureQuestion,
    offset: usize,
    wait: Duration,
) -> Result<CallersPage, GraphMiss> {
    record_stage("graph_billed", Value::from(0));
    if !question.addressable {
        return Err(GraphFallback::Unaddressable.into());
    }
    let answer = ask_graph(
        client,
        project_id,
        wait,
        client.graph_usages_page_once(&question.target, "function", project_id, offset),
        usages_failed,
    )
    .await?;
    callers_page(question, &answer, offset)
}

/// Ask the graph what changing the function breaks: one impact request
/// (the analysis of a signature change: the direct callers), sent once,
/// under the same status rules and within the same `wait` as a callers
/// question ([`answer_structure_question`]). `offset` is the first of the
/// answer's rows to show.
pub(crate) async fn answer_impact_question(
    client: &ContextStreamClient,
    project_id: Uuid,
    question: &StructureQuestion,
    offset: usize,
    wait: Duration,
) -> Result<ImpactPage, GraphMiss> {
    record_stage("graph_billed", Value::from(0));
    if !question.addressable {
        return Err(GraphFallback::Unaddressable.into());
    }
    let answer = ask_graph(
        client,
        project_id,
        wait,
        client.graph_impact_once(&question.target, project_id),
        impact_failed,
    )
    .await?;
    impact_page(question, &answer, offset)
}

/// Send `request` to the graph, once, within `wait`, under what the
/// graph's status says, and give its answer: the status rules of
/// [`answer_structure_question`]. `failed` says what a failed request
/// means.
async fn ask_graph<F>(
    client: &ContextStreamClient,
    project_id: Uuid,
    wait: Duration,
    request: F,
    failed: fn(&mcp_types::Error) -> GraphFallback,
) -> Result<Value, GraphMiss>
where
    F: std::future::Future<Output = mcp_types::Result<Value>> + Send,
{
    let until = tokio::time::Instant::now() + wait;
    let key = (client.credential_fingerprint().await, project_id);
    let page = async {
        record_stage("graph_billed", Value::from("possible"));
        arrived(tokio::time::timeout_at(until, request).await, failed)
    };
    let answer = match status_now(client, key, until) {
        StatusNow::Known(status) => {
            if let Some(why) = status.miss() {
                return Err(why.into());
            }
            page.await?
        }
        StatusNow::OnItsWay(said) => {
            if let Some(why) = status_by(said, until).await.miss() {
                return Err(why.into());
            }
            // Sent with less time left, the request could not answer in
            // time, and it would be charged.
            if until.saturating_duration_since(tokio::time::Instant::now()) < LEAST_TIME_FOR_USAGES
            {
                return Err(GraphFallback::Timeout.into());
            }
            page.await?
        }
        StatusNow::Started(mut read, left_alone) => {
            enum First {
                Status(GraphStatus),
                Page(Result<Value, GraphMiss>),
            }
            tokio::pin!(page);
            let first = tokio::select! {
                biased;
                status = &mut read => First::Status(status),
                page = &mut page => First::Page(page),
            };
            match first {
                First::Status(status) => {
                    if let Some(why) = status.miss() {
                        return Err(why.into());
                    }
                    page.await?
                }
                First::Page(Ok(answer)) => {
                    // The page is used only under a status that says the
                    // graph is current. One that does not come in time
                    // leaves the page unused.
                    if let Some(why) = read.await.miss() {
                        return Err(why.into());
                    }
                    answer
                }
                First::Page(Err(miss)) if miss.why == GraphFallback::UnknownTarget => {
                    // "The graph holds no such function" is said only of a
                    // graph whose status says it is current: a graph being
                    // built answers every name so.
                    if let Some(why) = read.await.miss() {
                        return Err(why.into());
                    }
                    return Err(miss);
                }
                First::Page(Err(miss)) => {
                    // Nothing waits for the status read, and it is not
                    // dropped: it finishes by its own deadline, with the
                    // caller's credentials, and is kept for the caller.
                    // Left alone, it runs no session refresh: the request
                    // it belongs to may have ended by then.
                    left_alone.send_replace(true);
                    drop(mcp_client::spawn_with_task_context(read));
                    return Err(miss);
                }
            }
        }
    };
    Ok(answer)
}

impl CallersPage {
    /// The API row the next answer starts at when `shown` callers are
    /// shown: the row after the last one shown, or the next page.
    fn next_offset(&self, shown: usize) -> Option<usize> {
        if shown < self.callers.len() {
            Some(self.offset + self.callers[shown.max(1) - 1].page_index + 1)
        } else {
            self.has_more.then_some(self.offset + self.returned)
        }
    }

    /// The paths of an answer that shows `shown` callers: the files of
    /// those callers and of every matched definition, and the files their
    /// ids name.
    pub(crate) fn paths(&self, shown: usize) -> impl Iterator<Item = &str> {
        self.callers
            .iter()
            .take(shown)
            .flat_map(|caller| [caller.file_path.as_str(), id_path(&caller.id)])
            .chain(
                self.matched
                    .iter()
                    .flat_map(|known| [known.file_path.as_str(), id_path(&known.id)]),
            )
    }

    /// The answer with its first `shown` callers and `listed` of the
    /// matched definitions, in the shape of a search answer. Every row
    /// holds the caller's id, name, file and line, and the definitions it
    /// calls when more than one matched (with one, it is the one in
    /// `matched_targets`). In `minimal`, a row leaves out an id that is its
    /// file and name.
    pub(crate) fn render(&self, shown: usize, listed: usize, minimal: bool) -> (String, Value) {
        let next = self.next_offset(shown);
        let several = self.matched.len() > 1;
        let complete = self.offset == 0 && !self.lower_bound && next.is_none();
        let count = match (complete, shown) {
            (true, 1) => "the 1 caller".to_string(),
            (true, _) => format!("all {shown} callers"),
            (false, 1) => "1 caller".to_string(),
            (false, _) => format!("{shown} callers"),
        };
        let span = if complete {
            String::new()
        } else {
            // More rows follow, or the API calls its total a floor.
            let total = if self.lower_bound || next.is_some() {
                format!("at least {}", self.total)
            } else {
                self.total.to_string()
            };
            let last = match next {
                Some(_) => "",
                None if self.lower_bound => ", the last the graph read",
                None => ", the last of them",
            };
            format!(
                ", usage rows {} to {} of {total} (calls and other uses){last}",
                self.offset + 1,
                next.unwrap_or(self.offset + self.returned)
            )
        };
        let rows = &self.callers[..shown];
        let lines = if rows.iter().all(|row| row.line.is_some()) {
            "each at the line where the caller is defined (the graph keeps no line for the call)"
        } else {
            "each at its definition line where the graph has one (it keeps no line for the call)"
        };
        let mut text = format!(
            "From the code graph ({GRAPH_SCOPE}): {count} of {}{span}, {lines}.",
            named(&self.matched, &self.target)
        );
        if let Some(next) = next {
            text.push_str(&format!(" Ask again with offset={next} for the next rows."));
        }
        text.push('\n');
        if several && listed > 0 {
            let definitions: Vec<String> = self
                .matched
                .iter()
                .take(listed)
                .map(|known| match known.line {
                    Some(line) => format!("`{}` ({}:{line})", known.id, known.file_path),
                    None => format!("`{}` ({})", known.id, known.file_path),
                })
                .collect();
            let more = match self.matched.len() - definitions.len() {
                0 => String::new(),
                more => format!(", and {more} more"),
            };
            text.push_str(&format!(
                "`{}` is defined at {}{more}.\n",
                self.target,
                definitions.join(", ")
            ));
        }
        let mut results = Vec::with_capacity(shown);
        for (index, row) in rows.iter().enumerate() {
            let in_file = format!("{}::", row.file_path);
            let shown_name = row.id.strip_prefix(&in_file).unwrap_or(&row.name);
            let location = match row.line {
                Some(line) => format!("{}:{line}", row.file_path),
                None => row.file_path.clone(),
            };
            text.push_str(&format!("{}. {location}  {shown_name}", index + 1));
            if row.node_type != "function" {
                text.push_str(&format!(" [{}]", row.node_type));
            }
            if !row.id.starts_with(&in_file) && row.id != row.file_path {
                text.push_str(&format!(" id `{}`", row.id));
            }
            if several {
                let ids: Vec<String> = row.target_ids.iter().map(|id| format!("`{id}`")).collect();
                text.push_str(&format!(" (calls {})", ids.join(", ")));
            }
            text.push('\n');
            let mut result = json!({"file_path": row.file_path, "breadcrumb": row.name});
            if let Some(line) = row.line {
                result["start_line"] = Value::from(line);
            }
            if !(minimal && row.id == format!("{in_file}{}", row.name)) {
                result["id"] = Value::from(row.id.clone());
            }
            if row.node_type != "function" {
                result["node_type"] = Value::from(row.node_type.clone());
            }
            if several {
                result["target_ids"] = json!(row.target_ids);
            }
            results.push(result);
        }
        let matched: Vec<Value> = self
            .matched
            .iter()
            .take(listed)
            .map(|known| {
                let mut definition = json!({"id": known.id, "file_path": known.file_path});
                if let Some(line) = known.line {
                    definition["start_line"] = Value::from(line);
                }
                definition
            })
            .collect();
        let mut structured = json!({
            "source": "code_graph",
            "scope": GRAPH_SCOPE,
            "relationship": "calls",
            "start_line_is": START_LINE_IS,
            "target": self.target,
            "matched_targets": matched,
            "results": results,
        });
        if listed < self.matched.len() {
            structured["matched_targets_total"] = Value::from(self.matched.len());
        }
        if complete {
            structured["complete"] = Value::Bool(true);
        } else {
            structured["total_usages"] = Value::from(self.total);
            if self.lower_bound {
                structured["total_usages_is_lower_bound"] = Value::Bool(true);
            }
        }
        if let Some(next) = next {
            structured["has_more"] = Value::Bool(true);
            structured["next_offset"] = Value::from(next);
        }
        (text, structured)
    }
}

/// A graph answer in the shape of a search answer, cut to its first rows:
/// the callers of a function, or what changing it reaches.
pub(crate) trait GraphPage: Send + Sync {
    /// The rows this answer can show, from its first on.
    fn rows_left(&self) -> usize;
    /// How many definitions the target matched.
    fn matched_count(&self) -> usize;
    /// The answer with its first `shown` rows and `listed` of the matched
    /// definitions, as text and structured content.
    fn render(&self, shown: usize, listed: usize, minimal: bool) -> (String, Value);
    /// Every path an answer of `shown` rows names.
    fn shown_paths(&self, shown: usize) -> Vec<&str>;
}

impl GraphPage for CallersPage {
    fn rows_left(&self) -> usize {
        self.callers.len()
    }

    fn matched_count(&self) -> usize {
        self.matched.len()
    }

    fn render(&self, shown: usize, listed: usize, minimal: bool) -> (String, Value) {
        CallersPage::render(self, shown, listed, minimal)
    }

    fn shown_paths(&self, shown: usize) -> Vec<&str> {
        self.paths(shown).collect()
    }
}

/// The walk an impact question asks for and its rows are: the direct
/// callers, one level.
const IMPACT_MODE: &str = "direct_callers";

/// A function the change reaches: one row of an impact answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Affected {
    pub(crate) id: String,
    pub(crate) file_path: String,
    /// The line where it is defined, when the graph gave it.
    pub(crate) line: Option<i64>,
    /// Its name as its id writes it (`Type.method` for a method).
    pub(crate) name: String,
}

/// What changing a function reaches, as the graph's impact analysis says
/// it for sure: every direct caller (functions only), and what the walk
/// did. The rows are all the analysis gave, in (file, line, id) order, so
/// a page past the first is the same list from `offset` on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImpactPage {
    /// The name or id asked for.
    pub(crate) target: String,
    pub(crate) matched: Vec<Definition>,
    pub(crate) affected: Vec<Affected>,
    /// The first row the answer shows.
    pub(crate) offset: usize,
    /// Whether the walk stopped with callers of callers left out: `None`
    /// when the graph did not check.
    pub(crate) cut: Option<bool>,
}

/// The name a function id writes after its file: `path::Type.method` is
/// `Type.method`.
fn id_name(id: &str) -> &str {
    id.split_once("::").map_or(id, |(_, name)| name)
}

/// What changing the function reaches, as an impact answer says it for
/// sure, or why it does not say it.
pub(crate) fn impact_page(
    question: &StructureQuestion,
    answer: &Value,
    offset: usize,
) -> Result<ImpactPage, GraphMiss> {
    read_impact_page(question, payload(answer), offset)
        .unwrap_or_else(|| Err(GraphFallback::NotCertain.into()))
}

fn read_impact_page(
    question: &StructureQuestion,
    answer: &Value,
    offset: usize,
) -> Option<Result<ImpactPage, GraphMiss>> {
    let non_empty = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let flag = |key: &str| answer.get(key).and_then(Value::as_bool);
    // The functions the target names. A definition whose node was not read
    // has no file: its id names it.
    let matched: Vec<Definition> = answer
        .get("matched_targets")?
        .as_array()?
        .iter()
        .map(|definition| {
            let id = non_empty(definition, "id")?;
            Some(Definition {
                file_path: non_empty(definition, "file_path")
                    .unwrap_or_else(|| id_path(&id).to_string()),
                line: definition.get("start_line").and_then(Value::as_i64),
                id,
            })
        })
        .collect::<Option<_>>()?;
    let analysis = answer.get("analysis")?;
    let affected_ids: Vec<&str> = answer
        .get("affected_functions")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()?;
    let details = answer.get("affected_function_details")?.as_array()?;
    flag("affected_function_details_truncated")?;
    if flag("matched_targets_truncated")? {
        return Some(Err(GraphFallback::TooManyDefinitions.into()));
    }
    // What was asked is what was walked: one level of direct callers,
    // functions only.
    if analysis.get("mode")?.as_str()? != IMPACT_MODE
        || analysis.get("includes_modules")?.as_bool()?
        || analysis.get("depth_limit")?.as_u64()? != 1
    {
        return None;
    }
    let cut = match analysis.get("cut")? {
        Value::Null => None,
        cut => Some(cut.as_bool()?),
    };
    if matched.is_empty() {
        // Nothing the change could reach was found for no function: the
        // name is something else's, or nothing's.
        if !affected_ids.is_empty() {
            return None;
        }
        return Some(Err(GraphFallback::UnknownTarget.into()));
    }
    if question.by_id && (matched.len() != 1 || matched[0].id != question.target) {
        return None;
    }
    // Every affected function is a row: at each line the graph gave for
    // it, or at none.
    let mut affected: Vec<Affected> = Vec::with_capacity(affected_ids.len());
    for id in &affected_ids {
        if id.is_empty() {
            return None;
        }
        let mut placed = false;
        for detail in details {
            if detail.get("id").and_then(Value::as_str) != Some(*id) {
                continue;
            }
            placed = true;
            affected.push(Affected {
                id: id.to_string(),
                file_path: non_empty(detail, "file_path")?,
                line: detail.get("start_line").and_then(Value::as_i64),
                name: id_name(id).to_string(),
            });
        }
        if !placed {
            affected.push(Affected {
                id: id.to_string(),
                file_path: id_path(id).to_string(),
                line: None,
                name: id_name(id).to_string(),
            });
        }
    }
    affected.sort_by(|a, b| {
        (&a.file_path, a.line.is_none(), a.line, &a.id).cmp(&(
            &b.file_path,
            b.line.is_none(),
            b.line,
            &b.id,
        ))
    });
    affected.dedup();
    let named = named(&matched, &question.target);
    if affected.is_empty() {
        let (it, them) = match matched.len() {
            1 => ("the function ", "it"),
            _ => ("", "them"),
        };
        return Some(Err(GraphMiss {
            why: GraphFallback::NoCallers,
            note: Some(format!(
                "The code graph holds {it}{named} and lists no function that calls {them} ({GRAPH_SCOPE})."
            )),
            note_paths: definition_paths(&matched),
        }));
    }
    if offset >= affected.len() {
        let total = affected.len();
        return Some(Err(GraphMiss {
            why: GraphFallback::End,
            note: Some(format!(
                "The code graph lists no more direct callers of {named} after row {offset}: it lists {total} in all ({GRAPH_SCOPE})."
            )),
            note_paths: definition_paths(&matched),
        }));
    }
    Some(Ok(ImpactPage {
        target: question.target.clone(),
        matched,
        affected,
        offset,
        cut,
    }))
}

impl ImpactPage {
    fn rows(&self, shown: usize) -> &[Affected] {
        let end = (self.offset + shown).min(self.affected.len());
        &self.affected[self.offset.min(end)..end]
    }

    /// The one line that says what the walk did.
    fn walk_line(&self) -> &'static str {
        match self.cut {
            Some(true) => "Walk: direct callers only (1 level, functions only); cut: some of them have callers of their own, not listed here.",
            Some(false) => "Walk: direct callers only (1 level, functions only); none of them has a caller of its own.",
            None => "Walk: direct callers only (1 level, functions only); whether they have callers of their own was not checked.",
        }
    }

    /// The matched definition, with its place: the one function, or the
    /// functions of that name.
    fn named_with_place(&self) -> String {
        match self.matched.as_slice() {
            [one] => match one.line {
                Some(line) => format!("`{}` ({}:{line})", one.id, one.file_path),
                None => format!("`{}` ({})", one.id, one.file_path),
            },
            many => format!("the {} functions named `{}`", many.len(), self.target),
        }
    }
}

impl GraphPage for ImpactPage {
    fn rows_left(&self) -> usize {
        self.affected.len() - self.offset
    }

    fn matched_count(&self) -> usize {
        self.matched.len()
    }

    /// The answer with its first `shown` rows from `offset` and `listed`
    /// of the matched definitions. Every row holds the function's file,
    /// line and name (its id in the structured half, and in the text when
    /// the id is not its file and name), and the text holds the whole
    /// answer: the count, the matched definition, what the walk did and
    /// where the next rows start.
    fn render(&self, shown: usize, listed: usize, minimal: bool) -> (String, Value) {
        let rows = self.rows(shown);
        let total = self.affected.len();
        let after = self.offset + rows.len();
        let next = (after < total).then_some(after);
        let whole = self.offset == 0 && next.is_none();
        let its = if self.matched.len() == 1 {
            "its"
        } else {
            "their"
        };
        let count = match (whole, total) {
            (true, 1) => format!("{its} 1 direct caller"),
            (true, _) => format!("all {total} of {its} direct callers"),
            (false, _) => format!(
                "{its} direct callers {} to {after} of {total}",
                self.offset + 1
            ),
        };
        let lines = if rows.iter().all(|row| row.line.is_some()) {
            "each at the line where the caller is defined (the graph keeps no line for the call)"
        } else {
            "each at its definition line where the graph gave one (it keeps no line for the call)"
        };
        let mut text = format!(
            "From the code graph ({GRAPH_SCOPE}): what changing {} reaches, {count}, {lines}.",
            self.named_with_place()
        );
        if let Some(next) = next {
            text.push_str(&format!(" Ask again with offset={next} for the next rows."));
        }
        text.push('\n');
        if self.matched.len() > 1 && listed > 0 {
            let definitions: Vec<String> = self
                .matched
                .iter()
                .take(listed)
                .map(|known| match known.line {
                    Some(line) => format!("`{}` ({}:{line})", known.id, known.file_path),
                    None => format!("`{}` ({})", known.id, known.file_path),
                })
                .collect();
            let more = match self.matched.len() - definitions.len() {
                0 => String::new(),
                more => format!(", and {more} more"),
            };
            text.push_str(&format!(
                "`{}` is defined at {}{more}; the rows do not say which of them each calls.\n",
                self.target,
                definitions.join(", ")
            ));
        }
        text.push_str(self.walk_line());
        text.push('\n');
        let mut results = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            let in_file = format!("{}::", row.file_path);
            let location = match row.line {
                Some(line) => format!("{}:{line}", row.file_path),
                None => row.file_path.clone(),
            };
            text.push_str(&format!(
                "{}. {location}  {}",
                self.offset + index + 1,
                row.name
            ));
            if !row.id.starts_with(&in_file) {
                text.push_str(&format!(" id `{}`", row.id));
            }
            text.push('\n');
            let mut result = json!({"file_path": row.file_path, "breadcrumb": row.name});
            if let Some(line) = row.line {
                result["start_line"] = Value::from(line);
            }
            if !(minimal && row.id == format!("{in_file}{}", row.name)) {
                result["id"] = Value::from(row.id.clone());
            }
            results.push(result);
        }
        let matched: Vec<Value> = self
            .matched
            .iter()
            .take(listed)
            .map(|known| {
                let mut definition = json!({"id": known.id, "file_path": known.file_path});
                if let Some(line) = known.line {
                    definition["start_line"] = Value::from(line);
                }
                definition
            })
            .collect();
        let mut structured = json!({
            "source": "code_graph",
            "scope": GRAPH_SCOPE,
            "question": Asked::Impact.as_str(),
            "relationship": "calls",
            "start_line_is": START_LINE_IS,
            "target": self.target,
            "matched_targets": matched,
            "walk": {
                "mode": IMPACT_MODE,
                "depth_limit": 1,
                "includes_modules": false,
                "cut": self.cut,
            },
            "results": results,
            "total": total,
        });
        if listed < self.matched.len() {
            structured["matched_targets_total"] = Value::from(self.matched.len());
        }
        if whole {
            structured["direct_callers_complete"] = Value::Bool(true);
        }
        if let Some(next) = next {
            structured["has_more"] = Value::Bool(true);
            structured["next_offset"] = Value::from(next);
        }
        (text, structured)
    }

    fn shown_paths(&self, shown: usize) -> Vec<&str> {
        self.rows(shown)
            .iter()
            .flat_map(|row| [row.file_path.as_str(), id_path(&row.id)])
            .chain(
                self.matched
                    .iter()
                    .flat_map(|known| [known.file_path.as_str(), id_path(&known.id)]),
            )
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(query: &str) -> Option<(String, bool, bool)> {
        structure_question(query)
            .filter(|question| question.asked == Asked::Callers)
            .map(|question| (question.target, question.by_id, question.addressable))
    }

    fn asked_impact(query: &str) -> Option<(String, bool, bool)> {
        structure_question(query)
            .filter(|question| question.asked == Asked::Impact)
            .map(|question| (question.target, question.by_id, question.addressable))
    }

    #[test]
    fn a_callers_question_names_one_function_written_as_code() {
        for (query, target, by_id, addressable) in [
            ("who calls handle_request", "handle_request", false, true),
            (
                "What calls CheckPullMergeable?",
                "CheckPullMergeable",
                false,
                true,
            ),
            (
                "callers of getPullWorkingLockKey",
                "getPullWorkingLockKey",
                false,
                true,
            ),
            (
                "find callers of `parse_config`",
                "parse_config",
                false,
                true,
            ),
            (
                "where is handle_request called",
                "handle_request",
                false,
                true,
            ),
            (
                "where is handle_request called from?",
                "handle_request",
                false,
                true,
            ),
            ("where do we call parse()", "parse", false, true),
            (
                "who calls store/repo.go::save_all",
                "store/repo.go::save_all",
                true,
                true,
            ),
            (
                "who calls main.go::Repo.Save()",
                "main.go::Repo.Save",
                true,
                true,
            ),
            ("who calls Repo.Save()", "Repo.Save", false, false),
            (
                "who calls Repository.GetBranch",
                "Repository.GetBranch",
                false,
                false,
            ),
            ("who calls scope::dedup", "scope::dedup", false, false),
            // After a file's path the name is code, whatever its letters.
            (
                "who calls store/repo.go::Repo.Save",
                "store/repo.go::Repo.Save",
                true,
                true,
            ),
            (
                "who calls src/app/api/items/route.ts::GET",
                "src/app/api/items/route.ts::GET",
                true,
                true,
            ),
            (
                "who calls render.py::Renderer.html",
                "render.py::Renderer.html",
                true,
                true,
            ),
            ("who calls main.go::RUN()", "main.go::RUN", true, true),
        ] {
            assert_eq!(
                asked(query),
                Some((target.to_string(), by_id, addressable)),
                "{query}"
            );
        }
    }

    #[test]
    fn files_capitals_paths_and_words_are_no_callers_question() {
        for query in [
            "who calls config.go",
            "who calls App.prod.ini",
            "who calls Repo.Save",
            "who calls Renderer.html",
            "who calls README",
            "who calls API_KEY()",
            "who calls GET",
            "who calls src/api::GET",
            "who calls ../route.ts::GET",
            "who calls route.ts::",
            "who calls route.ts::GET-items",
            "who calls src/api/routes",
            "who calls src/api::save_all",
            "who calls ../repo.go::save_all",
            "who calls /etc/passwd::save_all",
            "who calls store/repo.go::a.b.c",
            "who calls store/repo.go::.Save()",
            "who calls support",
            "who calls Login",
            "who calls the support line",
            "who calls",
            "where is called",
            "where is handle_request used",
            "who uses handle_request",
            "usages of handle_request()",
            "tell me who calls handle_request",
        ] {
            assert_eq!(structure_question(query), None, "{query}");
        }
    }

    fn by_name(target: &str) -> StructureQuestion {
        StructureQuestion {
            asked: Asked::Callers,
            target: target.to_string(),
            by_id: false,
            addressable: true,
        }
    }

    fn usages_answer() -> Value {
        json!({"data": {
            "usages": [
                {"id": "a.go::A.run", "file_path": "a.go", "name": "run", "usage_type": "CALLS",
                 "node_type": "function", "line_number": 3, "target_id": "s.go::save",
                 "target_ids": ["s.go::save"]},
                {"id": "m.go", "file_path": "m.go", "name": "m.go", "usage_type": "IMPORTS",
                 "node_type": "module", "target_id": "s.go::save", "target_ids": ["s.go::save"]},
                {"id": "z.go", "file_path": "z.go", "name": "z.go", "usage_type": "CALLS",
                 "node_type": "Module", "target_id": "s.go::save", "target_ids": ["s.go::save"]},
            ],
            "total_count": 3, "total_usages": 3, "total_usages_is_lower_bound": false,
            "offset": 0, "limit": 100, "has_more": false, "order": "file_path,line,id",
            "match_kind": "name",
            "matched_targets": [{"id": "s.go::save", "file_path": "s.go", "start_line": 9,
                                 "node_kind": "function"}],
            "matched_targets_truncated": false, "definitions_read_truncated": false,
            "matched_targets_cap": 50, "target_state": "found_with_usages",
            "target_kinds": ["function"], "line_number_refers_to": "user_definition_start",
        }})
    }

    #[test]
    fn a_page_is_its_calls_at_their_place_in_the_apis_page() {
        let page = callers_page(&by_name("save"), &usages_answer(), 0).unwrap();
        let rows: Vec<(&str, Option<i64>, &str, usize)> = page
            .callers
            .iter()
            .map(|row| {
                (
                    row.id.as_str(),
                    row.line,
                    row.node_type.as_str(),
                    row.page_index,
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("a.go::A.run", Some(3), "function", 0),
                ("z.go", None, "module", 2)
            ]
        );
        assert_eq!(page.returned, 3);
        // One caller shown of two: the next answer starts after it.
        let (text, structured) = page.render(1, 1, false);
        assert_eq!(structured["next_offset"], 1);
        assert!(text.contains("1. a.go:3  A.run\n"), "{text}");
        let (text, structured) = page.render(2, 1, true);
        assert_eq!(structured["complete"], true);
        assert!(text.contains("all 2 callers of `s.go::save`"), "{text}");
        assert_eq!(structured["results"][0]["id"], "a.go::A.run");
    }

    /// A page past the first with no call on it and no row after it, of a
    /// total that is exact, is the end of the callers and says so. The
    /// first page, a total that is a floor and rows the total says follow
    /// are not; a page with rows after it says to ask for them.
    #[test]
    fn a_later_page_with_no_call_and_no_row_after_it_is_the_end() {
        let import = json!({"id": "m.go", "file_path": "m.go", "name": "m.go",
            "usage_type": "IMPORTS", "node_type": "module", "target_id": "s.go::save",
            "target_ids": ["s.go::save"]});
        let miss = |usages: Value, offset: usize, total: u64, changes: &[(&str, Value)]| {
            let mut answer = usages_answer();
            let data = answer["data"].as_object_mut().unwrap();
            data.insert("usages".to_string(), usages);
            data.insert("offset".to_string(), json!(offset));
            data.insert("total_usages".to_string(), json!(total));
            for (key, value) in changes {
                data.insert(key.to_string(), value.clone());
            }
            callers_page(&by_name("save"), &answer, offset).unwrap_err()
        };
        let end = miss(json!([import]), 3, 4, &[]);
        assert_eq!(end.why, GraphFallback::End);
        assert_eq!(
            end.note.as_deref(),
            Some("The code graph lists no more callers of `s.go::save` after usage row 3: usage row 4 is another use, not a call, and is the last (this project's indexed graph only).")
        );
        assert_eq!(end.note_paths, ["s.go", "s.go"]);
        let empty = miss(json!([]), 4, 4, &[]);
        assert_eq!(empty.why, GraphFallback::End);
        assert_eq!(
            empty.note.as_deref(),
            Some("The code graph lists no more callers of `s.go::save` after usage row 4: it has 4 usage rows (calls and other uses) in all (this project's indexed graph only).")
        );
        for (name, usages, offset, total, changes) in [
            ("the first page", json!([import]), 0, 1, vec![]),
            (
                "a total that is a floor",
                json!([import]),
                3,
                4,
                vec![("total_usages_is_lower_bound", json!(true))],
            ),
            (
                "an empty page of a floor",
                json!([]),
                4,
                4,
                vec![("total_usages_is_lower_bound", json!(true))],
            ),
            ("rows the total says follow", json!([import]), 3, 9, vec![]),
        ] {
            let miss = miss(usages, offset, total, &changes);
            assert_eq!(
                (miss.why, miss.note),
                (GraphFallback::NotCertain, None),
                "{name}"
            );
        }
        let more = miss(json!([import]), 3, 9, &[("has_more", json!(true))]);
        assert_eq!(more.why, GraphFallback::NotCertain);
        assert_eq!(
            more.note.as_deref(),
            Some("The code graph's usage rows 4 to 4 of `s.go::save` are other uses, not calls (this project's indexed graph only); ask again with offset=4 for the next rows.")
        );
    }

    /// What the ordinary answer says of the graph after each miss: what
    /// the page says for sure on any page; past the first page, that the
    /// graph is not current, or that it gave no answer (not the end of the
    /// callers), which is also all that is said of a hidden path, of a
    /// status that could not be read, of a checkout whose indexed root is
    /// not known and of one with edits the index has not seen; and nothing
    /// for a question the graph cannot be asked.
    #[test]
    fn each_miss_says_its_own_fact_or_nothing() {
        use GraphFallback::*;
        let noted = |why: GraphFallback| GraphMiss {
            note: Some("what the page says".to_string()),
            ..why.into()
        };
        let no_answer =
            "No code graph answer at offset 100; this does not mean there are no more callers.";
        for why in [Error, Timeout, NotCertain, DoesNotFit] {
            assert_eq!(GraphMiss::from(why).said(0), None, "{why:?}");
            assert_eq!(
                GraphMiss::from(why).said(100).as_deref(),
                Some(no_answer),
                "{why:?}"
            );
        }
        assert_eq!(GraphMiss::from(Stale).said(0), None);
        for miss in [GraphMiss::from(Stale), noted(Stale)] {
            assert_eq!(
                miss.said(100).as_deref(),
                Some("The code graph is not current for this project.")
            );
        }
        // A note that rests on a path the checkout hides is never said.
        for why in [StatusUnread, LocalPaths, RootUnknown, LocalEdits] {
            for miss in [GraphMiss::from(why), noted(why)] {
                assert_eq!(miss.clone().said(0), None, "{why:?}");
                assert_eq!(miss.said(100).as_deref(), Some(no_answer), "{why:?}");
            }
        }
        // A question the graph is not asked, for this request or this
        // session, says nothing of the graph.
        for why in [
            Unaddressable,
            RequestShape,
            NoSessionProject,
            OtherWorkspace,
            ScopeCorrected,
            LocalTwin,
            OtherProject,
            SearchedElsewhere,
            CheckoutProject,
        ] {
            for offset in [0, 100] {
                assert_eq!(GraphMiss::from(why).said(offset), None, "{why:?}");
                assert_eq!(noted(why).said(offset), None, "{why:?}");
            }
        }
        for why in [NoCallers, End, NotCertain] {
            for offset in [0, 100] {
                assert_eq!(
                    noted(why).said(offset).as_deref(),
                    Some("what the page says"),
                    "{why:?}"
                );
            }
        }
    }

    fn caller_and_project(n: u128) -> StatusKey {
        (None, Uuid::from_u128(n))
    }

    /// At most 10,000 status reads are kept: past that, the oldest go
    /// first, and the reads never grow past the cap.
    #[test]
    fn the_status_reads_kept_never_pass_the_cap_and_the_oldest_go_first() {
        const CAP: usize = 10_000;
        let start = Instant::now() - Duration::from_secs(30);
        let mut reads: StatusReads = (0..CAP as u128)
            .map(|n| {
                let at = start + Duration::from_micros(n as u64);
                (
                    caller_and_project(n),
                    StatusRead::Done(at, GraphStatus::Current),
                )
            })
            .collect();
        for n in CAP as u128..CAP as u128 + 50 {
            let read = StatusRead::Done(Instant::now(), GraphStatus::NotCurrent);
            keep(&mut reads, caller_and_project(n), read);
            assert!(reads.len() <= CAP, "{} reads kept", reads.len());
        }
        assert_eq!(reads.len(), CAP);
        assert!((0..50).all(|n| !reads.contains_key(&caller_and_project(n))));
        assert!((50..CAP as u128 + 50).all(|n| reads.contains_key(&caller_and_project(n))));
    }

    /// A status read older than a minute is gone: not used, and removed
    /// the next time the reads are looked at or one is kept. So is a read
    /// on its way that stopped before it found anything.
    #[test]
    fn a_status_read_older_than_a_minute_is_gone() {
        let old = Instant::now() - GRAPH_STATUS_TTL - Duration::from_secs(1);
        let (stopped, said) = watch::channel(None);
        drop(stopped);
        let mut reads: StatusReads = HashMap::new();
        reads.insert(
            caller_and_project(1),
            StatusRead::Done(old, GraphStatus::Current),
        );
        reads.insert(
            caller_and_project(2),
            StatusRead::Done(Instant::now(), GraphStatus::NotCurrent),
        );
        reads.insert(
            caller_and_project(3),
            StatusRead::Pending(Instant::now(), said),
        );
        assert!(read_within_the_minute(&mut reads, &caller_and_project(1)).is_none());
        assert!(!reads.contains_key(&caller_and_project(1)));
        assert!(!reads.contains_key(&caller_and_project(3)));
        assert!(matches!(
            read_within_the_minute(&mut reads, &caller_and_project(2)),
            Some(StatusRead::Done(_, GraphStatus::NotCurrent))
        ));
        reads.insert(
            caller_and_project(4),
            StatusRead::Done(old, GraphStatus::Current),
        );
        let read = StatusRead::Done(Instant::now(), GraphStatus::Current);
        keep(&mut reads, caller_and_project(5), read);
        assert!(!reads.contains_key(&caller_and_project(4)));
        assert_eq!(reads.len(), 2);
    }

    /// Each field the answer rests on, missing or saying otherwise, makes
    /// the answer not certain.
    #[test]
    fn an_answer_missing_what_it_rests_on_is_not_certain() {
        let changes: &[(&str, Value)] = &[
            ("order", json!("unordered")),
            ("order", Value::Null),
            ("offset", json!(100)),
            ("offset", Value::Null),
            ("line_number_refers_to", json!("call_site")),
            ("matched_targets_truncated", json!(true)),
            ("definitions_read_truncated", json!(true)),
            ("match_kind", json!("path_suffix")),
            ("matched_targets", json!([])),
            ("matched_targets", Value::Null),
            ("target_state", json!("found_usages_unknown")),
            ("target_state", json!("unknown")),
            ("target_state", Value::Null),
            ("total_usages", Value::Null),
            ("has_more", Value::Null),
            ("total_usages_is_lower_bound", Value::Null),
        ];
        for (key, value) in changes {
            let mut answer = usages_answer();
            let data = answer["data"].as_object_mut().unwrap();
            if value.is_null() {
                data.remove(*key);
            } else {
                data.insert(key.to_string(), value.clone());
            }
            let miss = callers_page(&by_name("save"), &answer, 0).unwrap_err();
            assert_eq!(
                (miss.why, miss.note),
                (GraphFallback::NotCertain, None),
                "{key}: {value}"
            );
        }
        for (field, value) in [
            ("file_path", json!("")),
            ("id", Value::Null),
            ("target_ids", json!(["other.go::save"])),
            ("target_ids", json!([])),
        ] {
            let mut answer = usages_answer();
            answer["data"]["usages"][0][field] = value.clone();
            let miss = callers_page(&by_name("save"), &answer, 0).unwrap_err();
            assert_eq!(miss.why, GraphFallback::NotCertain, "{field}: {value}");
        }
        // An id asked for is answered only for that id.
        let by_id = StructureQuestion {
            asked: Asked::Callers,
            target: "t.go::save".to_string(),
            by_id: true,
            addressable: true,
        };
        let mut answer = usages_answer();
        answer["data"]["match_kind"] = json!("id");
        assert!(callers_page(&by_id, &answer, 0).is_err());
    }

    /// "What breaks if I change X" and its close phrasings, X written as
    /// code exactly as a callers question takes it, are impact questions.
    #[test]
    fn an_impact_question_names_one_function_written_as_code() {
        for (query, target, by_id, addressable) in [
            (
                "what breaks if I change CheckPullMergeable",
                "CheckPullMergeable",
                false,
                true,
            ),
            (
                "What breaks if I change handle_request?",
                "handle_request",
                false,
                true,
            ),
            (
                "what would break if I change `parse_config`",
                "parse_config",
                false,
                true,
            ),
            (
                "what breaks if we change processAvatarImage",
                "processAvatarImage",
                false,
                true,
            ),
            (
                "what breaks if I change the signature of GenerateRandomAvatar",
                "GenerateRandomAvatar",
                false,
                true,
            ),
            ("what breaks if I modify parse()", "parse", false, true),
            (
                "what breaks if handle_request changes",
                "handle_request",
                false,
                true,
            ),
            (
                "what does changing SetRepoDefaultBranch break",
                "SetRepoDefaultBranch",
                false,
                true,
            ),
            (
                "what depends on handle_request",
                "handle_request",
                false,
                true,
            ),
            (
                "who depends on handle_request()",
                "handle_request",
                false,
                true,
            ),
            (
                "impact of changing handle_request",
                "handle_request",
                false,
                true,
            ),
            (
                "What is the impact of changing ComputeBlobHash?",
                "ComputeBlobHash",
                false,
                true,
            ),
            (
                "what's the impact of changing IsUserMergeWhitelisted",
                "IsUserMergeWhitelisted",
                false,
                true,
            ),
            (
                "what is affected by changing handle_request",
                "handle_request",
                false,
                true,
            ),
            (
                "what would break if I change store/repo.go::Repo.Save",
                "store/repo.go::Repo.Save",
                true,
                true,
            ),
            (
                "what breaks if I change Repo.Save()",
                "Repo.Save",
                false,
                false,
            ),
            ("what depends on scope::dedup", "scope::dedup", false, false),
        ] {
            assert_eq!(
                asked_impact(query),
                Some((target.to_string(), by_id, addressable)),
                "{query}"
            );
            assert_eq!(asked(query), None, "{query}");
        }
    }

    /// Words, files, names in capitals, paths and more than one name are
    /// no impact question, as they are no callers question.
    #[test]
    fn impact_phrasings_of_words_files_and_capitals_are_no_question() {
        for query in [
            "what breaks if I change the support line",
            "what breaks if I change Login",
            "what depends on config.go",
            "what depends on App.test.ts",
            "what depends on README",
            "impact of changing MAX_RETRIES",
            "what depends on src/api/routes",
            "what breaks if I change handle_request and parse_config",
            "tell me what breaks if I change handle_request",
            "what breaks if I change",
            "what breaks",
        ] {
            assert_eq!(structure_question(query), None, "{query}");
        }
    }

    fn impact_question(target: &str) -> StructureQuestion {
        StructureQuestion {
            asked: Asked::Impact,
            target: target.to_string(),
            by_id: target.contains("::"),
            addressable: true,
        }
    }

    /// The impact answer for `CheckPullMergeable` as the API writes it
    /// (`ImpactAnalysisResponse`, inside the `data` envelope): three direct
    /// callers, each with its file and line, one matched definition, and a
    /// walk of one level that stopped with callers of callers left out.
    fn impact_answer() -> Value {
        json!({"success": true, "data": {
            "directly_affected": 3,
            "affected_functions": [
                "routers/api/v1/repo/pull.go::checkPullMergeable",
                "routers/web/repo/pull.go::MergePullRequest",
                "services/automerge/automerge.go::handlePullRequestAutoMerge",
            ],
            "affected_modules": [],
            "risk_level": "Low",
            "recommendations": ["LOW RISK: This change has minimal impact."],
            "analysis": {"mode": "direct_callers", "includes_modules": false,
                         "depth_limit": 1, "depth_walked": 1, "cut": true},
            "affected_function_details": [
                {"id": "routers/api/v1/repo/pull.go::checkPullMergeable",
                 "file_path": "routers/api/v1/repo/pull.go", "start_line": 832,
                 "node_kind": "function"},
                {"id": "routers/web/repo/pull.go::MergePullRequest",
                 "file_path": "routers/web/repo/pull.go", "start_line": 1001,
                 "node_kind": "function"},
                {"id": "services/automerge/automerge.go::handlePullRequestAutoMerge",
                 "file_path": "services/automerge/automerge.go", "start_line": 139,
                 "node_kind": "function"},
            ],
            "affected_function_details_truncated": false,
            "matched_targets": [
                {"id": "services/pull/check.go::CheckPullMergeable",
                 "file_path": "services/pull/check.go", "start_line": 140,
                 "node_kind": "function"},
            ],
            "matched_targets_truncated": false,
        }})
    }

    fn impact_with(changes: &[(&str, Value)]) -> Value {
        let mut answer = impact_answer();
        let data = answer["data"].as_object_mut().unwrap();
        for (key, value) in changes {
            if value.is_null() {
                data.remove(*key);
            } else {
                data.insert(key.to_string(), value.clone());
            }
        }
        answer
    }

    /// The direct callers, each at its line, the matched definition with
    /// its place, and one line on what the walk did, which says it was cut:
    /// the text holds the whole answer, and the structured half the same.
    #[test]
    fn an_impact_answer_is_every_direct_caller_and_what_the_walk_did() {
        let question = impact_question("CheckPullMergeable");
        let page = impact_page(&question, &impact_answer(), 0).unwrap();
        assert_eq!(page.rows_left(), 3);
        let (text, structured) = page.render(3, 1, false);
        assert_eq!(
            text,
            "From the code graph (this project's indexed graph only): what changing `services/pull/check.go::CheckPullMergeable` (services/pull/check.go:140) reaches, all 3 of its direct callers, each at the line where the caller is defined (the graph keeps no line for the call).\n\
             Walk: direct callers only (1 level, functions only); cut: some of them have callers of their own, not listed here.\n\
             1. routers/api/v1/repo/pull.go:832  checkPullMergeable\n\
             2. routers/web/repo/pull.go:1001  MergePullRequest\n\
             3. services/automerge/automerge.go:139  handlePullRequestAutoMerge\n"
        );
        assert_eq!(structured["source"], "code_graph");
        assert_eq!(structured["question"], "impact");
        assert_eq!(structured["total"], 3);
        assert_eq!(structured["direct_callers_complete"], true);
        assert!(structured.get("complete").is_none(), "{structured}");
        assert_eq!(
            structured["walk"],
            json!({"mode": "direct_callers", "depth_limit": 1, "includes_modules": false,
                   "cut": true})
        );
        assert_eq!(
            structured["matched_targets"],
            json!([{"id": "services/pull/check.go::CheckPullMergeable",
                    "file_path": "services/pull/check.go", "start_line": 140}])
        );
        assert_eq!(
            structured["results"][0],
            json!({"file_path": "routers/api/v1/repo/pull.go", "start_line": 832,
                   "breadcrumb": "checkPullMergeable",
                   "id": "routers/api/v1/repo/pull.go::checkPullMergeable"})
        );
        // In `minimal`, a row leaves out an id that is its file and name.
        let (_, minimal) = page.render(3, 1, true);
        assert!(minimal["results"][0].get("id").is_none(), "{minimal}");
        assert_eq!(
            page.shown_paths(1),
            vec![
                "routers/api/v1/repo/pull.go",
                "routers/api/v1/repo/pull.go",
                "services/pull/check.go",
                "services/pull/check.go"
            ]
        );
    }

    /// The walk line says what the graph checked: cut, not cut, or not
    /// checked. None of them calls the list of direct callers anything
    /// but that.
    #[test]
    fn the_walk_line_says_whether_the_walk_was_cut() {
        let question = impact_question("CheckPullMergeable");
        for (cut, line) in [
            (
                json!(true),
                "cut: some of them have callers of their own, not listed here.",
            ),
            (json!(false), "none of them has a caller of its own."),
            (
                Value::Null,
                "whether they have callers of their own was not checked.",
            ),
        ] {
            let mut answer = impact_answer();
            answer["data"]["analysis"]["cut"] = cut.clone();
            let page = impact_page(&question, &answer, 0).unwrap();
            let (text, structured) = page.render(3, 1, false);
            assert!(
                text.lines().nth(1).unwrap().ends_with(line),
                "{cut}: {text}"
            );
            assert_eq!(structured["walk"]["cut"], cut);
        }
    }

    /// Rows past the limit are paged from the answer's own list: the next
    /// offset is the row after the last one shown, and a later page shows
    /// the same list from there.
    #[test]
    fn an_impact_answer_pages_its_rows() {
        let question = impact_question("CheckPullMergeable");
        let page = impact_page(&question, &impact_answer(), 0).unwrap();
        let (text, structured) = page.render(2, 1, false);
        assert!(
            text.contains(
                "`services/pull/check.go::CheckPullMergeable` (services/pull/check.go:140) reaches, its direct callers 1 to 2 of 3,"
            ),
            "{text}"
        );
        assert!(
            text.contains("Ask again with offset=2 for the next rows."),
            "{text}"
        );
        assert_eq!(structured["next_offset"], 2);
        assert!(structured.get("direct_callers_complete").is_none());
        let later = impact_page(&question, &impact_answer(), 2).unwrap();
        assert_eq!(later.rows_left(), 1);
        let (text, structured) = later.render(1, 1, false);
        assert!(text.contains("direct callers 3 to 3 of 3"), "{text}");
        assert!(
            text.contains("3. services/automerge/automerge.go:139  handlePullRequestAutoMerge"),
            "{text}"
        );
        assert!(structured.get("next_offset").is_none());
        // Past the last row: the end, said plainly.
        let end = impact_page(&question, &impact_answer(), 3).unwrap_err();
        assert_eq!(end.why, GraphFallback::End);
        assert_eq!(
            end.note.as_deref(),
            Some("The code graph lists no more direct callers of `services/pull/check.go::CheckPullMergeable` after row 3: it lists 3 in all (this project's indexed graph only).")
        );
    }

    /// A function the graph gave no line for is a row at its file, from
    /// its id, and the answer does not say every row is at its line.
    #[test]
    fn a_function_without_its_details_is_a_row_without_a_line() {
        let question = impact_question("CheckPullMergeable");
        let mut answer = impact_answer();
        answer["data"]["affected_function_details"]
            .as_array_mut()
            .unwrap()
            .remove(1);
        answer["data"]["affected_function_details_truncated"] = json!(true);
        let page = impact_page(&question, &answer, 0).unwrap();
        let (text, structured) = page.render(3, 1, false);
        assert!(
            text.contains("2. routers/web/repo/pull.go  MergePullRequest\n"),
            "{text}"
        );
        assert!(text.contains("where the graph gave one"), "{text}");
        assert!(
            !text.contains("each at the line where the caller is defined"),
            "{text}"
        );
        assert!(structured["results"][1].get("start_line").is_none());
    }

    /// Several functions of one name: each is listed with its place, and
    /// the rows are said not to tell which each calls.
    #[test]
    fn several_matched_functions_are_listed() {
        let question = impact_question("SharedHelper");
        let answer = impact_with(&[(
            "matched_targets",
            json!([
                {"id": "store/mirror.go::SharedHelper", "file_path": "store/mirror.go",
                 "start_line": 9, "node_kind": "function"},
                {"id": "store/repo.go::SharedHelper", "file_path": "", "start_line": null,
                 "node_kind": "function"},
            ]),
        )]);
        let page = impact_page(&question, &answer, 0).unwrap();
        let (text, structured) = page.render(3, 10, false);
        assert!(
            text.contains("what changing the 2 functions named `SharedHelper` reaches, all 3 of their direct callers,"),
            "{text}"
        );
        assert!(
            text.contains("`SharedHelper` is defined at `store/mirror.go::SharedHelper` (store/mirror.go:9), `store/repo.go::SharedHelper` (store/repo.go); the rows do not say which of them each calls.\n"),
            "{text}"
        );
        assert_eq!(
            structured["matched_targets"][1]["file_path"],
            "store/repo.go"
        );
    }

    /// What the answer rests on, missing or saying otherwise, is no answer;
    /// a name the graph holds as no function, and one more functions share
    /// than the analysis covers, are said to be that.
    #[test]
    fn an_impact_answer_missing_what_it_rests_on_is_not_given() {
        let question = impact_question("CheckPullMergeable");
        for (key, value) in [
            ("analysis", Value::Null),
            (
                "analysis",
                json!({"mode": "transitive_callers", "includes_modules": true, "depth_limit": 10,
                       "depth_walked": 3, "cut": false}),
            ),
            (
                "analysis",
                json!({"mode": "direct_callers", "includes_modules": false, "depth_limit": 2,
                       "depth_walked": 1, "cut": false}),
            ),
            ("affected_functions", Value::Null),
            ("affected_function_details", Value::Null),
            ("affected_function_details_truncated", Value::Null),
            ("matched_targets", Value::Null),
            ("matched_targets_truncated", Value::Null),
        ] {
            let miss =
                impact_page(&question, &impact_with(&[(key, value.clone())]), 0).unwrap_err();
            assert_eq!(miss.why, GraphFallback::NotCertain, "{key}: {value}");
        }
        let too_many = impact_with(&[("matched_targets_truncated", json!(true))]);
        assert_eq!(
            impact_page(&question, &too_many, 0).unwrap_err().why,
            GraphFallback::TooManyDefinitions
        );
        // Nothing of that name is a function, and nothing was reached.
        let unknown = impact_with(&[
            ("matched_targets", json!([])),
            ("affected_functions", json!([])),
            ("affected_function_details", json!([])),
        ]);
        assert_eq!(
            impact_page(&question, &unknown, 0).unwrap_err().why,
            GraphFallback::UnknownTarget
        );
        // Callers of no matched function: not certain.
        let orphan = impact_with(&[("matched_targets", json!([]))]);
        assert_eq!(
            impact_page(&question, &orphan, 0).unwrap_err().why,
            GraphFallback::NotCertain
        );
        // An id asked for is answered only for that id.
        let by_id = impact_question("other/check.go::CheckPullMergeable");
        assert_eq!(
            impact_page(&by_id, &impact_answer(), 0).unwrap_err().why,
            GraphFallback::NotCertain
        );
        let by_its_id = impact_question("services/pull/check.go::CheckPullMergeable");
        assert!(impact_page(&by_its_id, &impact_answer(), 0).is_ok());
    }

    /// A function nothing calls is one sentence before the ordinary
    /// search, which names it.
    #[test]
    fn a_function_no_function_calls_is_said_in_one_sentence() {
        let question = impact_question("CheckPullMergeable");
        let idle = impact_with(&[
            ("affected_functions", json!([])),
            ("affected_function_details", json!([])),
            (
                "analysis",
                json!({"mode": "direct_callers", "includes_modules": false, "depth_limit": 1,
                       "depth_walked": 0, "cut": false}),
            ),
        ]);
        let miss = impact_page(&question, &idle, 0).unwrap_err();
        assert_eq!(miss.why, GraphFallback::NoCallers);
        assert_eq!(
            miss.note_paths,
            ["services/pull/check.go", "services/pull/check.go"]
        );
        assert_eq!(
            miss.said_for(&question, 0).as_deref(),
            Some("The code graph holds the function `services/pull/check.go::CheckPullMergeable` and lists no function that calls it (this project's indexed graph only).")
        );
    }

    /// Every miss of an impact question says why in one line, on any page,
    /// naming no path; a callers question's misses say what they said
    /// before.
    #[test]
    fn every_impact_miss_says_why_in_one_line() {
        use GraphFallback::*;
        let question = impact_question("CheckPullMergeable");
        for (why, reason) in [
            (
                Stale,
                "the graph is older than the code index, or being rebuilt",
            ),
            (
                StatusUnread,
                "the graph's build status could not be read in time",
            ),
            (Error, "the graph request failed"),
            (Timeout, "the graph did not answer in time"),
            (
                UnknownTarget,
                "the graph holds no function `CheckPullMergeable`",
            ),
            (
                NotCertain,
                "the graph's answer does not say for sure what the change reaches",
            ),
            (
                LocalPaths,
                "a path in the graph's answer is not in this checkout",
            ),
            (
                RootUnknown,
                "the folder this checkout is indexed from is not known",
            ),
            (LocalEdits, "this checkout has edits the index has not seen"),
            (DoesNotFit, "the graph's answer does not fit the size limit"),
        ] {
            let line = format!("No code graph answer for `CheckPullMergeable`: {reason}.");
            for offset in [0, 100] {
                assert_eq!(
                    GraphMiss::from(why).said_for(&question, offset).as_deref(),
                    Some(line.as_str()),
                    "{why:?}"
                );
            }
        }
        // A note on a path the checkout hides is never said.
        let hidden = GraphMiss {
            why: LocalPaths,
            note: Some("The code graph holds the function `secret/x.go::F`".to_string()),
            note_paths: vec!["secret/x.go".to_string()],
        };
        assert!(!hidden.said_for(&question, 0).unwrap().contains("secret"));
        let too_many = GraphMiss::from(TooManyDefinitions)
            .said_for(&question, 0)
            .unwrap();
        assert!(too_many.contains("ask with one of their ids"), "{too_many}");
        // A question this request or session does not ask of the graph says
        // nothing of it.
        for why in [
            RequestShape,
            NoSessionProject,
            OtherWorkspace,
            ScopeCorrected,
            LocalTwin,
            OtherProject,
            SearchedElsewhere,
            CheckoutProject,
        ] {
            assert_eq!(GraphMiss::from(why).said_for(&question, 0), None, "{why:?}");
        }
        // A callers question is unchanged.
        let callers = StructureQuestion {
            asked: Asked::Callers,
            ..question.clone()
        };
        assert_eq!(GraphMiss::from(Error).said_for(&callers, 0), None);
    }
}
