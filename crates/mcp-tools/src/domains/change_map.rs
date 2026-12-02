//! The change map: for a request to change code, a short list of where the
//! change lives, built from the project's code index and call graph.
//!
//! `context` returns it with its answer when the setting is on: the
//! connection's `X-ContextStream-Change-Map` header, or, when the connection
//! states nothing, `CONTEXTSTREAM_CHANGE_MAP` in the server's environment. It
//! is off by default.
//!
//! How it is built, with no model call:
//! 1. The request is cut into sentences and clauses; each is one semantic
//!    search of the code index. Results outside source code and tests
//!    (generated files, lock files, translations, docs) are left out.
//! 2. The functions found (the seeds) are looked up in the call graph. A
//!    function that two or more seeds call or are called by, in a directory
//!    the seeds live in, is a shared call site; so is a function that two or
//!    more callers of a shared call site call.
//! 3. A seed stays when the graph ties it to another seed or a shared call
//!    site, or when it is one of the two best functions of its clause.
//!
//! Every path, name and caller comes from the index or the graph; nothing is
//! inferred. A line number is given only when the index has it: seeds carry
//! their chunk's first line, and a shared call site gets one only when a
//! text search for its signature returns the chunk with the same file and
//! name. The searches and the first graph round always run; the later rounds
//! run only while there is time, and past the build's deadline there is no map.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::join_all;
use mcp_client::{ContextStreamClient, RequestOptions};
use regex::Regex;
use serde_json::{json, Value};
use uuid::Uuid;

/// The header a connection sends to turn the map on or off for its `context`
/// calls (`ConfigOverride::change_map`).
pub const HEADER: &str = "x-contextstream-change-map";

/// The environment switch for a server whose connection states nothing: `on`,
/// `1`, `true` or `yes` turns the map on.
pub const ENV_SWITCH: &str = "CONTEXTSTREAM_CHANGE_MAP";

/// The longest the whole build may take before `context` answers without it.
pub const BUILD_DEADLINE: Duration = Duration::from_millis(3500);
/// Past this, the build stops reading the graph further and returns what it
/// has: the searches and the first graph round always run, the later rounds
/// (callers of shared call sites, what is further up, confirmed lines) only
/// while there is time.
const FURTHER_ROUNDS_BUDGET: Duration = Duration::from_millis(2200);
const SEARCH_TIMEOUT: Duration = Duration::from_millis(2000);
const GRAPH_TIMEOUT: Duration = Duration::from_millis(600);

const MAX_CLAUSES: usize = 6;
const SEARCH_LIMIT: usize = 30;
const KEPT_PER_CLAUSE: usize = 10;
const MAX_FUNCTION_SEEDS: usize = 10;
const MAX_TYPE_SEEDS: usize = 5;
const MAX_OTHER_FILES: usize = 4;
const MAX_TEST_SEEDS: usize = 4;
const MAX_SHARED_FROM_SEEDS: usize = 3;
const MAX_SHARED_FROM_CALLERS: usize = 2;
const MAX_CALLERS_EXPANDED: usize = 6;
const MAX_SITES_WALKED_UP: usize = 2;
const LEVELS_WALKED_UP: usize = 1;
const MAX_WALK_READS: usize = 8;
/// The map's own size limit, in characters (about 1,500 tokens).
pub const MAX_RENDERED_CHARS: usize = 6000;

/// Whether the map is on: the connection's own setting wins, then the
/// server's environment switch.
pub fn enabled() -> bool {
    setting(
        mcp_client::get_task_config_override().and_then(|config| config.change_map),
        std::env::var(ENV_SWITCH).ok().as_deref(),
    )
}

fn setting(connection: Option<bool>, environment: Option<&str>) -> bool {
    connection.unwrap_or_else(|| {
        environment.is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    })
}

const CHANGE_VERBS: &[&str] = &[
    "add",
    "allow",
    "build",
    "change",
    "create",
    "delete",
    "disable",
    "enable",
    "enforce",
    "expose",
    "extend",
    "fix",
    "implement",
    "introduce",
    "make",
    "migrate",
    "modify",
    "move",
    "prevent",
    "refactor",
    "remove",
    "rename",
    "replace",
    "require",
    "support",
    "update",
    "wire",
];

const STOP_WORDS: &[&str] = &[
    "a", "about", "all", "also", "an", "and", "any", "are", "as", "at", "be", "been", "but", "by",
    "can", "could", "do", "does", "each", "every", "for", "from", "had", "has", "have", "here",
    "how", "i", "if", "in", "into", "is", "it", "its", "just", "like", "made", "make", "may", "me",
    "might", "must", "my", "new", "no", "not", "of", "off", "on", "one", "only", "or", "our",
    "own", "per", "rather", "should", "so", "than", "that", "the", "their", "them", "then",
    "there", "these", "they", "this", "those", "to", "two", "use", "used", "using", "via", "was",
    "way", "ways", "we", "were", "what", "when", "where", "which", "while", "who", "will", "with",
    "without", "would", "you", "your",
];

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]+").unwrap());
static SENTENCE_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[.!?]\s+|\n+").unwrap());
static PARENTHESES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\([^)]*\)").unwrap());
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static EXCLUSION_LEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(leave|skip|don'?t|do not|never|avoid|ignore|without|no need|except)\b")
        .unwrap()
});
static CLAUSE_BREAK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[;:]|,\s+(?:and|but|so|then)\s+|,\s+(?:when|if|while)\s+|\s+and\s+(?:every|all|each|also)\s+")
        .unwrap()
});
static NOISE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|/)(vendor|node_modules|dist|build|target|third_party|testdata|fixtures?|__snapshots__|_mock_data|mocks?)/|\.generated\.|_generated\.|\.gen\.|\.pb\.go$|\.min\.(js|css)$|\.lock$|(^|/)(package-lock\.json|go\.sum|yarn\.lock|pnpm-lock\.yaml)$|\.(snap|svg|map)$",
    )
    .unwrap()
});
static DOC_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.(md|mdx|rst|txt|adoc)$").unwrap());
static TEST_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|/)(tests?|__tests__|spec|specs|e2e|integration)/|_test\.|\.test\.|\.spec\.|(^|/)test_[^/]*\.py$|Tests?\.(java|kt|cs)$",
    )
    .unwrap()
});
static DATA_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.(json|ya?ml|toml|ini|properties|po|xlf|csv|xml)$").unwrap()
});
static GO_RECEIVER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*func\s*\(\s*(?:[A-Za-z_]\w*\s+)?\*?\s*([A-Za-z_]\w*)").unwrap()
});

fn content_words(text: &str) -> Vec<String> {
    WORD.find_iter(text)
        .map(|word| word.as_str().to_ascii_lowercase())
        .filter(|word| !STOP_WORDS.contains(&word.as_str()))
        .collect()
}

/// Whether the message asks for a change to code: it has a change verb and
/// enough words to search with. A question or a short remark gets no map.
pub fn looks_like_change_request(message: &str) -> bool {
    let words: Vec<String> = WORD
        .find_iter(message)
        .map(|word| word.as_str().to_ascii_lowercase())
        .collect();
    if words.len() < 8 || content_words(message).len() < 5 {
        return false;
    }
    words
        .iter()
        .any(|word| CHANGE_VERBS.contains(&word.as_str()))
}

/// The searches a request is cut into: each sentence that says what to change
/// (parentheses dropped), and each of its clauses when it has several. A
/// sentence that says what to leave alone, or that has too few words to mean
/// anything on its own, is not searched.
pub fn clauses(message: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |clause: &str, out: &mut Vec<String>| {
        let clause = clause.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == ',');
        if !clause.is_empty() && !out.iter().any(|seen| seen.eq_ignore_ascii_case(clause)) {
            out.push(clause.to_string());
        }
    };
    // Keep the sentence's last character: split after it, not on it.
    let mut sentences: Vec<&str> = Vec::new();
    let mut start = 0;
    for boundary in SENTENCE_END.find_iter(message) {
        sentences.push(&message[start..boundary.start() + 1]);
        start = boundary.end();
    }
    sentences.push(&message[start..]);
    for sentence in sentences {
        let sentence = sentence.trim();
        if sentence.is_empty() || EXCLUSION_LEAD.is_match(sentence) {
            continue;
        }
        let without_parentheses = PARENTHESES.replace_all(sentence, " ");
        let sentence = SPACES.replace_all(&without_parentheses, " ");
        let sentence = sentence.trim_matches(|c: char| c.is_whitespace() || c == '.');
        if content_words(sentence).len() < 4 {
            continue;
        }
        push(sentence, &mut out);
        let parts: Vec<&str> = CLAUSE_BREAK
            .split(sentence)
            .filter(|part| content_words(part).len() >= 3)
            .collect();
        if parts.len() > 1 {
            for part in parts {
                push(part, &mut out);
            }
        }
    }
    out.truncate(MAX_CLAUSES);
    out
}

/// What a path is, for the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRole {
    Code,
    Test,
    /// Generated, vendored, lock or fixture files, translations, data and docs.
    Other,
}

pub fn path_role(path: &str) -> PathRole {
    if NOISE_PATH.is_match(path) || DOC_PATH.is_match(path) {
        return PathRole::Other;
    }
    if TEST_PATH.is_match(path) {
        return PathRole::Test;
    }
    if DATA_PATH.is_match(path) {
        return PathRole::Other;
    }
    PathRole::Code
}

fn is_function_kind(kind: &str) -> bool {
    matches!(kind, "function" | "method")
}

fn is_type_kind(kind: &str) -> bool {
    matches!(
        kind,
        "type" | "struct" | "class" | "interface" | "enum" | "trait"
    )
}

/// One row of a code search answer, as the map uses it.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexHit {
    pub file_path: String,
    pub start_line: u64,
    /// The chunk's last line, 0 when the index did not say.
    pub end_line: u64,
    pub name: String,
    pub kind: String,
    /// The chunk's first line of text, for a method's receiver.
    pub head: String,
}

impl IndexHit {
    fn from_value(row: &Value) -> Option<Self> {
        let metadata = row.get("metadata");
        let text = |key: &str| {
            metadata
                .and_then(|m| m.get(key))
                .and_then(Value::as_str)
                .unwrap_or("")
        };
        let file_path = row.get("file_path").and_then(Value::as_str)?.to_string();
        let start_line = row.get("start_line").and_then(Value::as_u64).unwrap_or(0);
        let end_line = row
            .get("end_line")
            .and_then(Value::as_u64)
            .or_else(|| {
                metadata
                    .and_then(|m| m.get("end_line"))
                    .and_then(Value::as_u64)
            })
            .unwrap_or(0);
        let head = row
            .get("content")
            .and_then(Value::as_str)
            .filter(|content| !content.is_empty())
            .unwrap_or_else(|| text("content"))
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        Some(Self {
            file_path,
            start_line,
            end_line,
            name: text("chunk_name").to_string(),
            kind: text("chunk_type").to_string(),
            head,
        })
    }
}

/// A function in the call graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphNode {
    pub id: String,
    pub name: String,
    pub file_path: String,
    pub signature: String,
}

impl GraphNode {
    fn from_value(node: &Value) -> Option<Self> {
        if node.get("type").and_then(Value::as_str) != Some("function") {
            return None;
        }
        Some(Self {
            id: node.get("id").and_then(Value::as_str)?.to_string(),
            name: node.get("name").and_then(Value::as_str)?.to_string(),
            file_path: node
                .get("file_path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            signature: node
                .get("signature")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }
}

/// What a function calls and what calls it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Neighbors {
    pub callees: Vec<GraphNode>,
    pub callers: Vec<GraphNode>,
}

/// Where the map's facts come from. The server's implementation asks the API;
/// tests answer from a table.
#[async_trait]
pub trait MapSource: Send + Sync {
    /// The code index's best rows for a text, by meaning.
    async fn semantic(&self, query: &str, limit: usize) -> Vec<IndexHit>;
    /// The code index's rows that contain a text.
    async fn keyword(&self, query: &str, limit: usize) -> Vec<IndexHit>;
    /// The functions a function calls and is called by.
    async fn neighbors(&self, function_id: &str) -> Neighbors;
    /// The functions that use a type.
    async fn type_users(&self, type_id: &str) -> Vec<GraphNode>;
}

/// The API as the map's source, scoped to one workspace and project.
pub struct ApiSource<'a> {
    pub client: &'a ContextStreamClient,
    pub workspace_id: Uuid,
    pub project_id: Uuid,
}

impl ApiSource<'_> {
    fn options(&self, timeout: Duration) -> RequestOptions {
        RequestOptions {
            workspace_id: Some(self.workspace_id),
            timeout: Some(timeout),
            retries: Some(0),
            ..Default::default()
        }
    }

    async fn search(
        &self,
        mode: &str,
        query: &str,
        limit: usize,
        timeout: Duration,
    ) -> Vec<IndexHit> {
        let query: String = query.chars().take(300).collect();
        let body = json!({
            "query": query,
            "limit": limit,
            "search_type": mode,
            "filters": {},
            // This project's own code only: the pass over linked workspaces
            // can hold a search's answer for a second and adds nothing here.
            "linked": false,
            "workspace_id": self.workspace_id,
            "project_id": self.project_id,
        });
        let answer = tokio::time::timeout(
            timeout,
            self.client.post_with_options::<Value, _>(
                &format!("/search/{mode}"),
                body,
                self.options(timeout),
            ),
        )
        .await;
        let Ok(Ok(answer)) = answer else {
            return Vec::new();
        };
        payload(&answer)
            .get("results")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(IndexHit::from_value).collect())
            .unwrap_or_default()
    }

    async fn graph(&self, path: &str, body: Value) -> Option<Value> {
        let answer = tokio::time::timeout(
            GRAPH_TIMEOUT,
            self.client
                .post_with_options::<Value, _>(path, body, self.options(GRAPH_TIMEOUT)),
        )
        .await;
        match answer {
            Ok(Ok(answer)) => Some(answer),
            _ => None,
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

#[async_trait]
impl MapSource for ApiSource<'_> {
    async fn semantic(&self, query: &str, limit: usize) -> Vec<IndexHit> {
        self.search("semantic", query, limit, SEARCH_TIMEOUT).await
    }

    async fn keyword(&self, query: &str, limit: usize) -> Vec<IndexHit> {
        // Only a call site's line rides on this: it gets a graph read's time.
        self.search("keyword", query, limit, GRAPH_TIMEOUT).await
    }

    async fn neighbors(&self, function_id: &str) -> Neighbors {
        let body = json!({
            "target": {"type": "function", "id": function_id},
            "workspace_id": self.workspace_id,
            "project_id": self.project_id,
            "max_depth": 1,
            "include_transitive": false,
        });
        let Some(answer) = self.graph("/graph/dependencies", body).await else {
            return Neighbors::default();
        };
        let nodes = |key: &str| -> Vec<GraphNode> {
            payload(&answer)
                .get(key)
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| row.get("node"))
                        .filter_map(GraphNode::from_value)
                        .filter(|node| node.id != function_id)
                        .collect()
                })
                .unwrap_or_default()
        };
        Neighbors {
            callees: nodes("dependencies"),
            callers: nodes("reverse_dependencies"),
        }
    }

    async fn type_users(&self, type_id: &str) -> Vec<GraphNode> {
        let body = json!({
            "target_id": type_id,
            "target_type": "type",
            "project_id": self.project_id.to_string(),
            "workspace_id": self.workspace_id,
        });
        let Some(answer) = self.graph("/graph/usages", body).await else {
            return Vec::new();
        };
        payload(&answer)
            .get("usages")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter(|row| {
                        row.get("node_type")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| kind.eq_ignore_ascii_case("function"))
                    })
                    .filter_map(|row| {
                        Some(GraphNode {
                            id: row.get("id").and_then(Value::as_str)?.to_string(),
                            name: row.get("name").and_then(Value::as_str)?.to_string(),
                            file_path: row
                                .get("file_path")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            signature: String::new(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// A place the searches found.
#[derive(Debug, Clone, PartialEq)]
pub struct Seed {
    pub hit: IndexHit,
    score: f64,
    /// The best place this seed took among the functions of one clause.
    best_function_rank: usize,
}

impl Seed {
    /// The call graph's id for this seed: `path::Name`, or `path::Receiver.Name`
    /// for a Go method (the graph names a method by its receiver).
    pub fn graph_id(&self) -> String {
        let receiver = if self.hit.file_path.ends_with(".go") {
            GO_RECEIVER
                .captures(&self.hit.head)
                .and_then(|found| found.get(1))
                .map(|name| name.as_str())
        } else {
            None
        };
        match receiver {
            Some(receiver) => format!("{}::{}.{}", self.hit.file_path, receiver, self.hit.name),
            None => format!("{}::{}", self.hit.file_path, self.hit.name),
        }
    }
}

/// A function several paths go through.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedCallSite {
    pub node: GraphNode,
    /// Its first and last line (the last 0 when unknown), when the index
    /// confirmed them.
    pub line: Option<(u64, u64)>,
    /// What calls it, tests left out.
    pub callers: Vec<GraphNode>,
    /// What calls those callers, one level above them: the routes, jobs and
    /// commands this call site is reached from.
    pub further_up: Vec<GraphNode>,
}

/// A function the request names by meaning, with what calls it.
#[derive(Debug, Clone, PartialEq)]
pub struct EntryPoint {
    pub hit: IndexHit,
    pub callers: Vec<GraphNode>,
}

/// A type the request touches, with the functions that use it.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeEntry {
    pub hit: IndexHit,
    pub users: Vec<GraphNode>,
}

/// The map.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChangeMap {
    pub shared: Vec<SharedCallSite>,
    pub entries: Vec<EntryPoint>,
    pub types: Vec<TypeEntry>,
    pub files: Vec<IndexHit>,
    pub tests: Vec<IndexHit>,
    /// Test files that call a function of the map.
    pub calling_tests: Vec<String>,
}

impl ChangeMap {
    pub fn is_empty(&self) -> bool {
        self.shared.is_empty() && self.entries.is_empty() && self.types.is_empty()
    }
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

fn rank_seeds(per_clause: Vec<Vec<IndexHit>>) -> Vec<Seed> {
    let mut seeds: BTreeMap<(String, u64), Seed> = BTreeMap::new();
    for rows in per_clause {
        let mut rank = 0usize;
        let mut function_rank = 0usize;
        for hit in rows {
            let role = path_role(&hit.file_path);
            if role == PathRole::Other {
                continue;
            }
            if rank >= KEPT_PER_CLAUSE {
                break;
            }
            let is_function =
                role == PathRole::Code && is_function_kind(&hit.kind) && !hit.name.is_empty();
            let seed = seeds
                .entry((hit.file_path.clone(), hit.start_line))
                .or_insert_with(|| Seed {
                    hit,
                    score: 0.0,
                    best_function_rank: usize::MAX,
                });
            seed.score += 1.0 / (5.0 + rank as f64);
            rank += 1;
            if is_function {
                seed.best_function_rank = seed.best_function_rank.min(function_rank);
                function_rank += 1;
            }
        }
    }
    let mut ranked: Vec<Seed> = seeds.into_values().collect();
    // Highest score first; the map key order (path, line) settles ties.
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
    ranked
}

/// The functions that two or more of `front` touch (call or are called by,
/// per `callers_too`), outside tests and inside `dirs`.
fn convergent(
    front: &[String],
    graph: &HashMap<String, Neighbors>,
    dirs: &HashSet<String>,
    callers_too: bool,
) -> Vec<(GraphNode, BTreeSet<String>)> {
    let mut found: BTreeMap<String, (GraphNode, BTreeSet<String>)> = BTreeMap::new();
    for id in front {
        let Some(neighbors) = graph.get(id) else {
            continue;
        };
        let callers = callers_too.then_some(&neighbors.callers);
        for node in neighbors
            .callees
            .iter()
            .chain(callers.into_iter().flatten())
        {
            if &node.id == id
                || path_role(&node.file_path) != PathRole::Code
                || !dirs.contains(directory(&node.file_path))
            {
                continue;
            }
            found
                .entry(node.id.clone())
                .or_insert_with(|| (node.clone(), BTreeSet::new()))
                .1
                .insert(id.clone());
        }
    }
    let mut shared: Vec<(GraphNode, BTreeSet<String>)> = found
        .into_values()
        .filter(|(_, by)| by.len() >= 2)
        .collect();
    shared.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.id.cmp(&b.0.id)));
    shared
}

fn code_callers(neighbors: Option<&Neighbors>) -> Vec<GraphNode> {
    neighbors
        .map(|n| {
            n.callers
                .iter()
                .filter(|caller| path_role(&caller.file_path) == PathRole::Code)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// The lines of a graph function, when a text search for its signature
/// returns the chunk with the same file and name. Never a guess.
async fn confirmed_line(source: &dyn MapSource, node: &GraphNode) -> Option<(u64, u64)> {
    let query = if node.signature.trim().is_empty() {
        node.name.clone()
    } else {
        node.signature.clone()
    };
    source
        .keyword(&query, 5)
        .await
        .into_iter()
        .find(|hit| hit.file_path == node.file_path && hit.name == node.name && hit.start_line > 0)
        .map(|hit| (hit.start_line, hit.end_line))
}

/// Build the map for a change request. `None` when the request gives nothing
/// to search with or the searches find no code.
pub async fn build(source: &dyn MapSource, message: &str) -> Option<ChangeMap> {
    let started = tokio::time::Instant::now();
    let time_left = || started.elapsed() < FURTHER_ROUNDS_BUDGET;
    let clauses = clauses(message);
    if clauses.is_empty() {
        return None;
    }
    let per_clause = join_all(
        clauses
            .iter()
            .map(|clause| source.semantic(clause, SEARCH_LIMIT)),
    )
    .await;
    let ranked = rank_seeds(per_clause);
    if ranked.is_empty() {
        return None;
    }

    let named = |seed: &&Seed| !seed.hit.name.is_empty();
    let code = |seed: &&Seed| path_role(&seed.hit.file_path) == PathRole::Code;
    let function_seeds: Vec<&Seed> = ranked
        .iter()
        .filter(code)
        .filter(named)
        .filter(|seed| is_function_kind(&seed.hit.kind))
        .take(MAX_FUNCTION_SEEDS)
        .collect();
    // One type per name: a repository often keeps old copies of a type under
    // the same name (one per schema migration); the best-placed one stands
    // for them.
    let mut type_names: HashSet<&str> = HashSet::new();
    let type_seeds: Vec<&Seed> = ranked
        .iter()
        .filter(code)
        .filter(named)
        .filter(|seed| is_type_kind(&seed.hit.kind))
        .filter(|seed| type_names.insert(seed.hit.name.as_str()))
        .take(MAX_TYPE_SEEDS)
        .collect();
    let files: Vec<IndexHit> = ranked
        .iter()
        .filter(code)
        .filter(|seed| {
            seed.hit.name.is_empty()
                || !(is_function_kind(&seed.hit.kind) || is_type_kind(&seed.hit.kind))
        })
        .take(MAX_OTHER_FILES)
        .map(|seed| seed.hit.clone())
        .collect();
    let tests: Vec<IndexHit> = ranked
        .iter()
        .filter(|seed| path_role(&seed.hit.file_path) == PathRole::Test)
        .take(MAX_TEST_SEEDS)
        .map(|seed| seed.hit.clone())
        .collect();

    // Round one: the seeds' own callers and callees, and the types' users.
    let seed_ids: Vec<String> = function_seeds.iter().map(|seed| seed.graph_id()).collect();
    let (seed_neighbors, type_users) = futures::join!(
        join_all(seed_ids.iter().map(|id| source.neighbors(id))),
        join_all(
            type_seeds
                .iter()
                .map(|seed| format!("{}::{}", seed.hit.file_path, seed.hit.name))
                .map(|id| async move { source.type_users(&id).await }),
        ),
    );
    let mut graph: HashMap<String, Neighbors> =
        seed_ids.iter().cloned().zip(seed_neighbors).collect();
    let dirs: HashSet<String> = function_seeds
        .iter()
        .map(|seed| directory(&seed.hit.file_path).to_string())
        .collect();
    let seed_set: HashSet<&String> = seed_ids.iter().collect();

    let around_seeds = convergent(&seed_ids, &graph, &dirs, true);
    let shared_from_seeds: Vec<GraphNode> = around_seeds
        .iter()
        .filter(|(node, _)| !seed_set.contains(&node.id))
        .take(MAX_SHARED_FROM_SEEDS)
        .map(|(node, _)| node.clone())
        .collect();

    // Round two, while there is time: what calls the shared call sites, and
    // their lines.
    let asked: &[GraphNode] = if time_left() { &shared_from_seeds } else { &[] };
    let (fetched, lines_from_seeds) = futures::join!(
        join_all(asked.iter().map(|node| source.neighbors(&node.id))),
        join_all(asked.iter().map(|node| confirmed_line(source, node))),
    );
    for (node, neighbors) in asked.iter().zip(fetched) {
        graph.insert(node.id.clone(), neighbors);
    }
    let mut shared_callers: Vec<GraphNode> = Vec::new();
    for node in &shared_from_seeds {
        for caller in code_callers(graph.get(&node.id)) {
            if !shared_callers.iter().any(|seen| seen.id == caller.id) {
                shared_callers.push(caller);
            }
        }
    }

    // Round three, while there is time: what those callers have in common.
    let to_fetch: Vec<String> = shared_callers
        .iter()
        .filter(|caller| !graph.contains_key(&caller.id))
        .take(if time_left() { MAX_CALLERS_EXPANDED } else { 0 })
        .map(|caller| caller.id.clone())
        .collect();
    let fetched = join_all(to_fetch.iter().map(|id| source.neighbors(id))).await;
    for (id, neighbors) in to_fetch.into_iter().zip(fetched) {
        graph.insert(id, neighbors);
    }
    let caller_ids: Vec<String> = shared_callers
        .iter()
        .map(|caller| caller.id.clone())
        .filter(|id| graph.contains_key(id))
        .collect();
    let known: HashSet<&String> = shared_from_seeds.iter().map(|node| &node.id).collect();
    let shared_from_callers: Vec<(GraphNode, BTreeSet<String>)> =
        convergent(&caller_ids, &graph, &dirs, false)
            .into_iter()
            .filter(|(node, _)| !known.contains(&node.id) && !seed_set.contains(&node.id))
            .take(MAX_SHARED_FROM_CALLERS)
            .collect();

    let mut shared: Vec<SharedCallSite> = Vec::new();
    for (at, node) in shared_from_seeds.iter().enumerate() {
        shared.push(SharedCallSite {
            node: node.clone(),
            line: lines_from_seeds.get(at).copied().flatten(),
            callers: code_callers(graph.get(&node.id)),
            further_up: Vec::new(),
        });
    }
    let from_seeds = shared.len();
    for (node, by) in &shared_from_callers {
        let callers = shared_callers
            .iter()
            .filter(|caller| by.contains(&caller.id))
            .cloned()
            .collect();
        shared.push(SharedCallSite {
            node: node.clone(),
            line: None,
            callers,
            further_up: Vec::new(),
        });
    }

    // Walk up from the first shared call sites, while there is time: what
    // calls their callers, one round of graph reads per level for all of them
    // together. The first round also confirms the lines of the call sites
    // found in round three.
    let walked = shared.len().min(MAX_SITES_WALKED_UP);
    let mut levels: Vec<Vec<GraphNode>> = shared[..walked]
        .iter()
        .map(|site| site.callers.clone())
        .collect();
    let mut seen: Vec<HashSet<String>> = shared[..walked]
        .iter()
        .map(|site| {
            site.callers
                .iter()
                .map(|caller| caller.id.clone())
                .chain(std::iter::once(site.node.id.clone()))
                .collect()
        })
        .collect();
    for level_at in 0..LEVELS_WALKED_UP {
        if !time_left() {
            break;
        }
        let mut missing: Vec<String> = Vec::new();
        for node in levels.iter().flatten() {
            if !graph.contains_key(&node.id) && !missing.contains(&node.id) {
                missing.push(node.id.clone());
            }
        }
        missing.truncate(MAX_WALK_READS);
        let unconfirmed: &[(GraphNode, BTreeSet<String>)] = if level_at == 0 {
            &shared_from_callers
        } else {
            &[]
        };
        let (fetched, lines) = futures::join!(
            join_all(missing.iter().map(|id| source.neighbors(id))),
            join_all(
                unconfirmed
                    .iter()
                    .map(|(node, _)| confirmed_line(source, node))
            ),
        );
        for (site, line) in shared[from_seeds..].iter_mut().zip(lines) {
            site.line = line;
        }
        for (id, neighbors) in missing.into_iter().zip(fetched) {
            graph.insert(id, neighbors);
        }
        for ((site, level), seen) in shared[..walked].iter_mut().zip(&mut levels).zip(&mut seen) {
            let mut next: Vec<GraphNode> = Vec::new();
            for node in level.iter() {
                for caller in code_callers(graph.get(&node.id)) {
                    if seen.insert(caller.id.clone()) {
                        next.push(caller);
                    }
                }
            }
            site.further_up.extend(next.iter().cloned());
            *level = next;
        }
    }

    // A seed stays when the graph ties it to another seed or to a shared call
    // site, or when it was one of the two best functions of a clause.
    let mut tied: HashSet<String> = HashSet::new();
    for (node, by) in &around_seeds {
        tied.extend(by.iter().cloned());
        if seed_set.contains(&node.id) {
            tied.insert(node.id.clone());
        }
    }
    for id in &seed_ids {
        if let Some(neighbors) = graph.get(id) {
            if neighbors
                .callees
                .iter()
                .chain(&neighbors.callers)
                .any(|node| &node.id != id && seed_set.contains(&node.id))
            {
                tied.insert(id.clone());
            }
        }
    }
    let entries: Vec<EntryPoint> = function_seeds
        .iter()
        .zip(&seed_ids)
        .filter(|(seed, id)| tied.contains(*id) || seed.best_function_rank <= 1)
        .map(|(seed, id)| EntryPoint {
            hit: seed.hit.clone(),
            callers: code_callers(graph.get(id)),
        })
        .collect();

    let types: Vec<TypeEntry> = type_seeds
        .iter()
        .zip(type_users)
        .map(|(seed, users)| TypeEntry {
            hit: seed.hit.clone(),
            users: users
                .into_iter()
                .filter(|user| path_role(&user.file_path) == PathRole::Code)
                .collect(),
        })
        .collect();

    let mut calling_tests: BTreeSet<String> = BTreeSet::new();
    for neighbors in graph.values() {
        for caller in &neighbors.callers {
            if path_role(&caller.file_path) == PathRole::Test
                && !tests.iter().any(|test| test.file_path == caller.file_path)
            {
                calling_tests.insert(caller.file_path.clone());
            }
        }
    }

    let map = ChangeMap {
        shared,
        entries,
        types,
        files,
        tests,
        calling_tests: calling_tests.into_iter().take(4).collect(),
    };
    (!map.is_empty()).then_some(map)
}

fn callers_text(callers: &[GraphNode], limit: usize, label: &str) -> String {
    if callers.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = callers
        .iter()
        .take(limit)
        .map(|caller| format!("{} {}", caller.file_path, caller.name))
        .collect();
    let more = callers.len().saturating_sub(limit);
    let more = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    format!(" <- {label}: {}{more}", shown.join("; "))
}

/// `path:first-last`, `path:first` when the last line is unknown, or the path.
fn place(path: &str, first: u64, last: u64) -> String {
    if first == 0 {
        path.to_string()
    } else if last > first {
        format!("{path}:{first}-{last}")
    } else {
        format!("{path}:{first}")
    }
}

fn located(hit: &IndexHit) -> String {
    let place = place(&hit.file_path, hit.start_line, hit.end_line);
    if hit.name.is_empty() {
        place
    } else {
        format!("{place} {}", hit.name)
    }
}

/// The map as the text `context` returns, at most `MAX_RENDERED_CHARS` long.
/// Whole lines only: a line that would pass the limit ends the text.
pub fn render(map: &ChangeMap) -> String {
    let mut lines: Vec<String> = vec![
        "[CHANGE_MAP] Where this change likely lives. Read these first, in one batch, before searching: the numbers after a path are the definition's lines in the indexed commit, and the callers come from its call graph.".to_string(),
    ];
    if !map.shared.is_empty() {
        lines.push("Shared call sites (several paths below go through these):".to_string());
        for site in &map.shared {
            let (first, last) = site.line.unwrap_or((0, 0));
            let place = place(&site.node.file_path, first, last);
            lines.push(format!(
                "- {place} {}{}",
                site.node.name,
                callers_text(&site.callers, 5, "called by")
            ));
            if !site.further_up.is_empty() {
                lines.push(format!(
                    " {}",
                    callers_text(&site.further_up, 6, "further up")
                ));
            }
        }
    }
    if !map.entries.is_empty() {
        lines.push("Entry points:".to_string());
        for entry in &map.entries {
            lines.push(format!(
                "- {}{}",
                located(&entry.hit),
                callers_text(&entry.callers, 3, "called by")
            ));
        }
    }
    if !map.types.is_empty() {
        lines.push("Types:".to_string());
        for entry in &map.types {
            lines.push(format!(
                "- {}{}",
                located(&entry.hit),
                callers_text(&entry.users, 3, "used by")
            ));
        }
    }
    if !map.files.is_empty() {
        let files: Vec<String> = map.files.iter().map(located).collect();
        lines.push(format!("Related files: {}", files.join("; ")));
    }
    let tests: Vec<String> = map
        .tests
        .iter()
        .map(located)
        .chain(map.calling_tests.iter().cloned())
        .collect();
    if !tests.is_empty() {
        lines.push(format!("Tests: {}", tests.join("; ")));
    }

    let mut text = String::new();
    for line in lines {
        if text.len() + line.len() + 1 > MAX_RENDERED_CHARS {
            break;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&line);
    }
    text
}

/// The map's text for a `context` call, or `None`: the setting is off, the
/// message is not a change request, the scope is unknown, the build found
/// nothing or it passed its deadline.
pub async fn for_context(
    client: &ContextStreamClient,
    message: &str,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
) -> Option<String> {
    if !enabled() || !looks_like_change_request(message) {
        return None;
    }
    let source = ApiSource {
        client,
        workspace_id: workspace_id?,
        project_id: project_id?,
    };
    let started = std::time::Instant::now();
    let built = tokio::time::timeout(BUILD_DEADLINE, build(&source, message)).await;
    let outcome = match &built {
        Ok(Some(_)) => "built",
        Ok(None) => "empty",
        Err(_) => "deadline",
    };
    metrics::counter!("mcp_change_map_total", "outcome" => outcome).increment(1);
    metrics::histogram!("mcp_change_map_latency_ms", "outcome" => outcome)
        .record(started.elapsed().as_millis() as f64);
    built.ok().flatten().map(|map| render(&map))
}

#[cfg(test)]
#[path = "change_map_tests.rs"]
mod tests;
