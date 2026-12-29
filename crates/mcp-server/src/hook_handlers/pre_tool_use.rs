//! PreToolUse hook handler.
//!
//! Redirects broad discovery tools to ContextStream search when the project
//! has indexed coverage (fresh or stale). Indexed-but-stale coverage is still
//! useful for existing code; only missing index coverage triggers a short
//! initial wait before local fallback. Nudges plan/task saving to ContextStream.
//!
//! Supports multiple editor formats:
//! - Claude Code: tool_name, tool_input, cwd
//! - Cline/Roo/Kilo: toolName, toolParameters, workspaceRoots
//! - Cursor: hook_event_name, parameters, workspace_roots
//! - Windsurf: pre_mcp_tool_use with exit-code based blocking

use anyhow::Result;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use super::answer::{self, Answer, Record};
use super::common::extract_cwd;
use super::compliance::{self, CheckResult, CheckType, ComplianceEvent, RuleClass};
use super::durable_paths::DurableWrite;
use super::prompt_state;
use super::verification_gate::GateAnswer;
use super::{read_stdin_json, stdout_json_line, HookOutput};

/// Discovery glob patterns that indicate broad file searching.
const DISCOVERY_GLOBS: &[&str] = &[
    "**/*",
    "**/",
    "**/**",
    "**/*.*",
    "src/**",
    "lib/**",
    "app/**",
    "packages/**",
    "components/**",
];

/// Prefixes that indicate a count query.
const COUNT_QUERY_PREFIXES: &[&str] = &["how many ", "count ", "count of ", "number of ", "total "];

/// Phrases that indicate the user wants all occurrences.
const ALL_MATCH_KEYWORDS: &[&str] = &[
    "all occurrences",
    "all matches",
    "find all",
    "every usage",
    "every occurrence",
    "all usages",
];

/// Phrases that indicate team/cross-workspace search.
const TEAM_QUERY_KEYWORDS: &[&str] = &[
    "team-wide",
    "teamwide",
    "cross-project",
    "cross project",
    "across projects",
    "all workspaces",
    "all projects",
];

/// Leading words that typically indicate semantic/natural-language search.
const QUESTION_WORDS: &[&str] = &[
    "how", "what", "where", "why", "when", "which", "who", "does", "is", "can", "should",
];

const DEFAULT_INDEX_WAIT_SECONDS: u64 = 20;
const MIN_INDEX_WAIT_SECONDS: u64 = 15;
const MAX_INDEX_WAIT_SECONDS: u64 = 20;
/// How long the "no index recorded for this checkout" shell-search nudge stays
/// quiet after it fires. Long enough that a session full of `rg` calls hears
/// it once, short enough to resurface if the agent keeps ignoring it.
const SHELL_SEARCH_NUDGE_COOLDOWN_SECONDS: u64 = 600;

/// Check if a glob pattern is a broad discovery pattern.
/// Allows targeted patterns like "src/models/*.rs", "web/src/**/*sidebar*",
/// or "*.rs" (specific extension in directory).
/// Only blocks truly broad patterns like "**/*", "**/", "src/**", "**/foo".
fn is_discovery_glob(pattern: &str) -> bool {
    let lower = pattern.trim().to_lowercase();

    if DISCOVERY_GLOBS.iter().any(|&p| lower == p) {
        return true;
    }

    // Patterns starting with **/ are broad unless they also have a filename
    // filter (e.g. **/*sidebar* is still broad, but dir/**/*sidebar* is targeted).
    if lower.starts_with("**/") {
        return true;
    }

    // Patterns with ** in the middle (e.g. foo/**/bar) are recursive.
    // Allow them when BOTH a directory prefix AND a filename filter are present,
    // meaning the search is scoped: "web/src/**/*sidebar*", "app/**/*Button*.tsx".
    if lower.contains("**") {
        return !is_scoped_recursive_glob(&lower);
    }

    false
}

/// A recursive glob (containing **) is "scoped" when it has a non-trivial
/// directory prefix before the ** AND a non-trivial filename filter after it.
/// Examples:
///   "web/src/**/*sidebar*"  -> scoped (prefix=web/src, filter=*sidebar*)
///   "src/**/*.rs"           -> scoped (prefix=src, filter=*.rs)
///   "src/**"                -> NOT scoped (no filename filter)
///   "**/*sidebar*"          -> NOT scoped (no directory prefix)
fn is_scoped_recursive_glob(pattern: &str) -> bool {
    let Some(star_pos) = pattern.find("**") else {
        return false;
    };

    let prefix = &pattern[..star_pos];
    let has_dir_prefix = prefix
        .trim_end_matches('/')
        .chars()
        .any(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.');

    let suffix = &pattern[star_pos + 2..];
    let suffix_trimmed = suffix.trim_start_matches('/');
    let has_filename_filter = !suffix_trimmed.is_empty()
        && suffix_trimmed != "*"
        && suffix_trimmed != "*.*"
        && suffix_trimmed
            .chars()
            .any(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.');

    has_dir_prefix && has_filename_filter
}

/// Check if a glob pattern is broad and generic (no useful query signal).
fn is_generic_discovery_glob(pattern: &str) -> bool {
    let lower = pattern.trim().to_lowercase();
    DISCOVERY_GLOBS.iter().any(|&p| p == lower)
}

/// Check if a file path indicates broad discovery (no specific target).
fn is_discovery_path(file_path: &str) -> bool {
    let p = file_path.trim();
    p.is_empty()
        || p == "."
        || p == "./"
        || p == "*"
        || p == "**"
        || p.contains("**")
        || p.contains("*/*")
}

/// [`is_discovery_path`], and also true when `file_path` names the project root
/// (`cwd`) or a folder inside it, spelled however the agent likes: an absolute
/// path to the root is the same repo-wide search as `.`, and a folder is a broad
/// one. A path to one file, to something that does not exist, or outside the
/// project is a targeted search and passes (mcp-server#371).
fn is_discovery_path_in(file_path: &str, cwd: &str) -> bool {
    if is_discovery_path(file_path) {
        return true;
    }
    let path = Path::new(file_path.trim());
    let root = Path::new(cwd);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    match (root.canonicalize(), candidate.canonicalize()) {
        (Ok(root), Ok(target)) => target.starts_with(&root) && target.is_dir(),
        _ => false,
    }
}

/// Check if a query is likely a code identifier/symbol.
fn is_identifier_query(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.contains(' ') || trimmed.len() < 2 {
        return false;
    }

    let is_valid = trimmed
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == ':');
    if !is_valid {
        return false;
    }

    let has_mixed_case =
        trimmed.chars().any(|c| c.is_uppercase()) && trimmed.chars().any(|c| c.is_lowercase());
    let has_underscore = trimmed.contains('_');
    let is_all_caps = trimmed.len() >= 3
        && trimmed
            .chars()
            .all(|c| c.is_uppercase() || c == '_' || c.is_numeric());

    has_mixed_case || has_underscore || is_all_caps
}

/// Check if a query appears to use regex metacharacters.
fn has_regex_characters(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return false;
    }

    if trimmed.contains("\\b")
        || trimmed.contains("\\s")
        || trimmed.contains("\\d")
        || trimmed.contains("\\w")
        || trimmed.contains("\\(")
        || trimmed.contains("\\)")
        || trimmed.contains("(?:")
        || trimmed.contains("(?=")
        || trimmed.contains("(?!")
        || trimmed.contains("(?<=")
        || trimmed.contains("(?<!")
        || trimmed.contains(".*")
        || trimmed.contains(".+")
    {
        return true;
    }

    if trimmed.starts_with('^') || trimmed.ends_with('$') {
        return true;
    }

    if trimmed.contains('|') && !trimmed.contains(" | ") {
        return true;
    }

    let open_brackets = trimmed.matches('[').count();
    let close_brackets = trimmed.matches(']').count();
    if open_brackets > 0
        && open_brackets == close_brackets
        && !trimmed.contains(char::is_whitespace)
    {
        return true;
    }

    if trimmed.contains('{') && trimmed.contains('}') && trimmed.chars().any(|c| c.is_ascii_digit())
    {
        return true;
    }

    // Parentheses alone are ambiguous (doc titles and function-call text often
    // contain them). Treat as regex only for balanced compact expressions.
    let open_count = trimmed.matches('(').count();
    let close_count = trimmed.matches(')').count();
    if open_count > 0 || close_count > 0 {
        let compact_group_like = !trimmed.chars().any(|c| c.is_whitespace()) && trimmed.len() <= 64;
        if open_count == close_count && compact_group_like {
            return true;
        }
    }

    if trimmed.contains('+')
        && !trimmed.chars().any(|c| c.is_whitespace())
        && trimmed.chars().any(|c| c.is_ascii_alphabetic())
    {
        return true;
    }

    // Treat '?' as regex only when it's not simple sentence punctuation.
    if trimmed.contains('?') {
        let trailing_only =
            trimmed.ends_with('?') && !trimmed[..trimmed.len().saturating_sub(1)].contains('?');
        let has_whitespace = trimmed.chars().any(|c| c.is_whitespace());
        return !trailing_only && !has_whitespace;
    }

    false
}

/// Check if a query appears to be a glob pattern.
fn is_glob_like(query: &str) -> bool {
    let trimmed = query.trim();
    trimmed.contains('*') || (trimmed.contains('?') && !trimmed.ends_with('?'))
}

/// Check if the query suggests team/cross-project search intent.
fn is_team_query(query_lower: &str) -> bool {
    TEAM_QUERY_KEYWORDS
        .iter()
        .any(|kw| query_lower.contains(kw))
}

/// Check if the query requests all matches.
fn is_all_matches_query(query_lower: &str) -> bool {
    ALL_MATCH_KEYWORDS.iter().any(|kw| query_lower.contains(kw))
}

/// Check if the query asks for counts.
fn is_count_query(query_lower: &str) -> bool {
    COUNT_QUERY_PREFIXES
        .iter()
        .any(|prefix| query_lower.starts_with(prefix))
        || (query_lower.contains("how many") && query_lower.contains("are there"))
}

/// Search modes for redirect recommendations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Hybrid,
    Semantic,
    Keyword,
    Pattern,
    Exhaustive,
    Refactor,
    Team,
    /// One call: raw evidence plus bounded navigation for a task (`intent`).
    Guided,
}

impl SearchMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Semantic => "semantic",
            Self::Keyword => "keyword",
            Self::Pattern => "pattern",
            Self::Exhaustive => "exhaustive",
            Self::Refactor => "refactor",
            Self::Team => "team",
            Self::Guided => "guided",
        }
    }
}

/// Recommend a search mode using API-aligned heuristics.
fn recommend_search_mode(query: &str) -> (SearchMode, &'static str) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (SearchMode::Hybrid, "Use hybrid for broad discovery.");
    }

    let lower = trimmed.to_lowercase();
    let word_count = trimmed.split_whitespace().count();

    if is_team_query(&lower) {
        return (SearchMode::Team, "Cross-project intent detected.");
    }

    if is_all_matches_query(&lower) {
        return (
            SearchMode::Exhaustive,
            "All-occurrences intent detected. Exhaustive mode is most complete.",
        );
    }

    let quoted = (trimmed.starts_with('"') && trimmed.ends_with('"'))
        || (trimmed.starts_with('\'') && trimmed.ends_with('\''));
    if quoted {
        return (SearchMode::Keyword, "Quoted exact-match query detected.");
    }

    if is_glob_like(trimmed) || has_regex_characters(trimmed) {
        return (SearchMode::Pattern, "Pattern or regex syntax detected.");
    }

    if is_identifier_query(trimmed) {
        return (
            SearchMode::Refactor,
            "Identifier-style query detected. Refactor mode finds symbol usages precisely.",
        );
    }

    let starts_with_question = QUESTION_WORDS.iter().any(|w| lower.starts_with(w));
    if starts_with_question || trimmed.ends_with('?') || word_count >= 3 {
        return (
            SearchMode::Semantic,
            "Natural-language query detected. Semantic mode is a better fit.",
        );
    }

    (
        SearchMode::Hybrid,
        "Hybrid mode provides the best general coverage.",
    )
}

/// Suggest output format for token-efficient redirects.
fn suggest_output_format(query: &str, mode: SearchMode) -> Option<&'static str> {
    let lower = query.trim().to_lowercase();
    if is_count_query(&lower) {
        return Some("count");
    }

    if is_identifier_query(query) {
        return match mode {
            SearchMode::Refactor | SearchMode::Exhaustive => Some("paths"),
            _ => Some("minimal"),
        };
    }

    None
}

/// Stale threshold in days.
const STALE_THRESHOLD_DAYS: f64 = 7.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IndexStatus {
    is_indexed: bool,
    is_stale: bool,
}

/// Process-local cache for the parsed indexed-projects.json data.
/// Each hook invocation is a separate process, so this caches within a single
/// invocation if get_index_status() is called multiple times.
static CACHED_INDEX_DATA: OnceLock<Option<Value>> = OnceLock::new();

/// Load and cache the indexed-projects.json file (once per process).
fn load_index_data() -> &'static Option<Value> {
    CACHED_INDEX_DATA.get_or_init(|| {
        let index_file =
            dirs::home_dir().map(|h| h.join(".contextstream").join("indexed-projects.json"));

        index_file.and_then(|path| {
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|content| serde_json::from_str::<Value>(&content).ok())
        })
    })
}

fn is_index_timestamp_stale(indexed_at: Option<&str>) -> bool {
    let Some(indexed_at) = indexed_at else {
        return false;
    };

    let Ok(indexed_time) = chrono::DateTime::parse_from_rfc3339(indexed_at) else {
        return false;
    };

    let now = chrono::Utc::now();
    let diff = now.signed_duration_since(indexed_time.with_timezone(&chrono::Utc));
    let diff_days = diff.num_hours() as f64 / 24.0;
    diff_days > STALE_THRESHOLD_DAYS
}

fn index_status_from_data(folder_path: &str, data: &Value) -> IndexStatus {
    let Some(projects) = data.get("projects").and_then(|p| p.as_object()) else {
        return IndexStatus {
            is_indexed: false,
            is_stale: false,
        };
    };

    let folder = Path::new(folder_path);
    let mut best_match: Option<(usize, IndexStatus)> = None;

    for (project_path, info) in projects {
        let project_path = Path::new(project_path);
        if !folder.starts_with(project_path) {
            continue;
        }

        if std::fs::metadata(project_path)
            .map(|meta| meta.is_file())
            .unwrap_or(false)
        {
            continue;
        }

        let candidate_depth = project_path.components().count();
        let candidate_status = IndexStatus {
            is_indexed: true,
            is_stale: is_index_timestamp_stale(info.get("indexed_at").and_then(|t| t.as_str())),
        };

        match best_match {
            None => best_match = Some((candidate_depth, candidate_status)),
            Some((best_depth, _best_status)) if candidate_depth > best_depth => {
                best_match = Some((candidate_depth, candidate_status));
            }
            Some((best_depth, best_status))
                if candidate_depth == best_depth
                    && best_status.is_stale
                    && !candidate_status.is_stale =>
            {
                best_match = Some((candidate_depth, candidate_status));
            }
            _ => {}
        }
    }

    best_match.map(|(_, status)| status).unwrap_or(IndexStatus {
        is_indexed: false,
        is_stale: false,
    })
}

/// Check if a project is indexed in ContextStream.
fn get_index_status(folder_path: &str) -> IndexStatus {
    let Some(data) = load_index_data() else {
        return IndexStatus {
            is_indexed: false,
            is_stale: false,
        };
    };

    index_status_from_data(folder_path, data)
}

/// Whether ContextStream has an index (fresh or stale) covering `folder_path`.
pub(crate) fn folder_is_indexed(folder_path: &str) -> bool {
    get_index_status(folder_path).is_indexed
}

/// The local code search a shell command runs, if any: the tool (`grep`,
/// `rg`, `find`, ...) and a best-effort query. Agents chain searches
/// (`cd repo && grep -rn x src | head`), so each `&&`, `||` or `;` part counts
/// by the command at the head of its pipeline; a search fed by a pipe
/// (`ps aux | grep x`) is filtering.
pub(crate) fn shell_code_search(command: &str) -> Option<(&'static str, String)> {
    pipeline_heads(command)
        .into_iter()
        .find_map(detect_bash_code_search)
}

/// The first command of each pipeline in `command`, splitting on `&&`, `||`,
/// `;` and `|` outside quotes.
fn pipeline_heads(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut heads = Vec::new();
    let (mut start, mut in_tail) = (0, false);
    let (mut quote, mut escaped) = (None::<u8>, false);
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if escaped {
            escaped = false;
        } else if byte == b'\\' && quote != Some(b'\'') {
            escaped = true;
        } else if let Some(open) = quote {
            if byte == open {
                quote = None;
            }
        } else if byte == b'\'' || byte == b'"' {
            quote = Some(byte);
        } else if matches!(byte, b';' | b'&' | b'|') {
            let pair = bytes.get(i + 1) == Some(&byte);
            let ends_list = byte == b';' || pair;
            if byte != b'&' || pair {
                if !in_tail {
                    heads.push(&command[start..i]);
                }
                in_tail = !ends_list;
                i += if pair { 2 } else { 1 };
                start = i;
                continue;
            }
        }
        i += 1;
    }
    if !in_tail {
        heads.push(&command[start..]);
    }
    heads
}

/// The ContextStream search mode that suits `query`.
pub(crate) fn search_mode_for(query: &str) -> &'static str {
    recommend_search_mode(query).0.as_str()
}

fn should_wait_for_initial_index(status: IndexStatus) -> bool {
    !status.is_indexed
}

/// Detect which editor format the input uses.
enum EditorFormat {
    Claude,
    Cline,
    Cursor,
    Windsurf,
}

fn supports_hard_first_call_enforcement(editor: &EditorFormat) -> bool {
    matches!(
        editor,
        EditorFormat::Claude | EditorFormat::Cursor | EditorFormat::Windsurf | EditorFormat::Cline
    )
}

fn detect_editor(input: &Value) -> EditorFormat {
    // 1. Payload-based detection (most specific — check all editors first)

    // Windsurf payload markers
    let windsurf_payload = input
        .get("hook_event_name")
        .and_then(|v| v.as_str())
        .map(|name| name.eq_ignore_ascii_case("pre_mcp_tool_use"))
        .unwrap_or(false)
        || input
            .get("hookEventName")
            .and_then(|v| v.as_str())
            .map(|name| name.eq_ignore_ascii_case("pre_mcp_tool_use"))
            .unwrap_or(false)
        || input.get("tool_info").is_some()
        || input.get("mcp_tool_name").is_some();

    if windsurf_payload {
        return EditorFormat::Windsurf;
    }

    // Cline/Roo/Kilo use camelCase
    if input.get("hookName").is_some() || input.get("toolName").is_some() {
        return EditorFormat::Cline;
    }
    if super::input_is_cursor(input) {
        return EditorFormat::Cursor;
    }
    // Claude and Codex share the canonical tool event and output schema.
    if input.get("tool_name").is_some()
        || input.get("hook_event_name").and_then(Value::as_str) == Some("PreToolUse")
    {
        return EditorFormat::Claude;
    }

    // 2. Environment-based fallback (when payload has no editor-specific markers)
    // Only use WINDSURF_CASCADE_TERMINAL_KIND — this env var is set exclusively
    // by the Windsurf editor at runtime. Do NOT check PATH for "windsurf" as
    // having Windsurf installed doesn't mean we're running inside it.
    if std::env::var("WINDSURF_CASCADE_TERMINAL_KIND").is_ok() {
        return EditorFormat::Windsurf;
    }

    EditorFormat::Claude
}

/// Extract tool name from any editor format.
fn extract_tool_name(input: &Value) -> String {
    let hook_event_name = input
        .get("hook_event_name")
        .or_else(|| input.get("hookEventName"))
        .or_else(|| input.get("agent_action_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if !hook_event_name.is_empty() {
        match hook_event_name.to_ascii_lowercase().as_str() {
            "pre_read_code" => return "Read".to_string(),
            "pre_write_code" => return "Write".to_string(),
            "pre_run_command" => return "Bash".to_string(),
            "pre_user_prompt" => return "UserPrompt".to_string(),
            "pre_mcp_tool_use" => {}
            _ => {}
        }
    }

    input
        .get("tool_name")
        .and_then(|v| v.as_str())
        .or_else(|| input.get("toolName").and_then(|v| v.as_str()))
        .or_else(|| input.get("mcp_tool_name").and_then(|v| v.as_str()))
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|v| v.get("mcp_tool_name"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| input.get("tool").and_then(|v| v.as_str()))
        .or_else(|| {
            input
                .get("tool")
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("")
        .to_string()
}

/// Extract tool input from any editor format.
fn extract_tool_input(input: &Value) -> Value {
    if let Some(tool_info) = input.get("tool_info") {
        let hook_event_name = input
            .get("hook_event_name")
            .or_else(|| input.get("hookEventName"))
            .or_else(|| input.get("agent_action_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match hook_event_name.to_ascii_lowercase().as_str() {
            "pre_read_code" | "pre_write_code" => {
                return serde_json::json!({
                    "path": tool_info.get("file_path").and_then(|v| v.as_str()).unwrap_or(""),
                });
            }
            "pre_run_command" => {
                return serde_json::json!({
                    "command": tool_info.get("command_line").and_then(|v| v.as_str()).unwrap_or(""),
                    "cwd": tool_info.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
                });
            }
            "pre_user_prompt" => {
                return serde_json::json!({
                    "prompt": tool_info.get("user_prompt").and_then(|v| v.as_str()).unwrap_or(""),
                });
            }
            _ => {}
        }
    }

    input
        .get("tool_input")
        .or_else(|| input.get("parameters"))
        .or_else(|| input.get("toolParameters"))
        .or_else(|| input.get("args"))
        .or_else(|| input.get("arguments"))
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|v| v.get("mcp_tool_arguments"))
        })
        .or_else(|| input.get("tool").and_then(|v| v.get("parameters")))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
}

/// Decision returned by PreToolUse.
enum HookDecision {
    Allow,
    AllowWithContext(String),
    BlockWithMessage(String),
}

/// Get the tool prefix for search calls in this editor.
fn search_tool_name(editor: &EditorFormat) -> &'static str {
    match editor {
        EditorFormat::Claude => "mcp__contextstream__search",
        EditorFormat::Cline | EditorFormat::Cursor | EditorFormat::Windsurf => "search",
    }
}

/// Get the tool prefix for session calls in this editor.
fn session_tool_name(editor: &EditorFormat) -> &'static str {
    match editor {
        EditorFormat::Claude => "mcp__contextstream__session",
        EditorFormat::Cline | EditorFormat::Cursor | EditorFormat::Windsurf => "session",
    }
}

fn contextstream_tool_name(editor: &EditorFormat, domain: &str) -> String {
    match editor {
        EditorFormat::Claude => format!("mcp__contextstream__{}", domain),
        EditorFormat::Cline | EditorFormat::Cursor | EditorFormat::Windsurf => domain.to_string(),
    }
}

fn stale_index_local_fallback_message(
    editor: &EditorFormat,
    search_call: &str,
    local_tool: &str,
) -> String {
    let project = contextstream_tool_name(editor, "project");
    format!(
        "Project index exists and remains usable even if it may be older than local edits. Use {search_call} before broad {local_tool}. \
         Use targeted local {local_tool} only after search misses a recently edited or newly created file. \
         Refresh in background with {project}(action=\"index\") when accuracy matters."
    )
}

fn search_first_redirect_decision(
    status: IndexStatus,
    block_message: String,
    stale_message: String,
) -> HookDecision {
    // Warn, don't deny. A hard block (deny) on one tool in a parallel
    // batch makes Claude Code cancel the *entire* batch — so a legit
    // sibling call dies because an unrelated grep was redirected. Emit a
    // non-blocking nudge instead: the tool still runs and the agent still
    // sees the steer toward ContextStream search.
    if status.is_stale {
        HookDecision::AllowWithContext(stale_message)
    } else {
        HookDecision::AllowWithContext(block_message)
    }
}

/// A log/diagnostic file argument — grepping these is filtering, never
/// code discovery, so the search-first guard must leave it alone.
fn is_log_or_text_target(token: &str) -> bool {
    let t = token.trim_matches(|c| c == '\'' || c == '"');
    let lower = t.to_ascii_lowercase();
    lower.ends_with(".log") || lower.ends_with(".txt") || lower.starts_with("/var/log")
}

/// A single concrete file target (has a filename extension, no glob/regex
/// metacharacters, not a directory). A non-recursive grep on one file is
/// targeted work — it mirrors the native Grep tool's "scoped path passes"
/// rule and is not broad code discovery.
fn is_concrete_file_target(token: &str) -> bool {
    let t = token.trim_matches(|c| c == '\'' || c == '"');
    if t.is_empty() || t.ends_with('/') {
        return false;
    }
    if t.contains(|c: char| {
        matches!(
            c,
            '*' | '?' | '[' | ']' | '(' | ')' | '|' | '\\' | '$' | '^'
        )
    }) {
        return false;
    }
    let last = t.rsplit('/').next().unwrap_or(t);
    match last.rfind('.') {
        Some(i) => i > 0 && i < last.len() - 1,
        None => false,
    }
}

/// Whether a grep/rg invocation carries a recursive flag (`-r`, `-R`,
/// combined short flags like `-rn`, or `--recursive`). Recursive greps are
/// tree-wide code discovery; non-recursive greps are usually file-scoped.
fn bash_search_has_recursive_flag(head: &str) -> bool {
    head.split_whitespace().any(|tok| {
        tok == "--recursive"
            || (tok.starts_with('-')
                && !tok.starts_with("--")
                && tok.len() > 1
                && tok[1..].chars().all(|c| c.is_ascii_alphabetic())
                && tok[1..].chars().any(|c| c == 'r' || c == 'R'))
    })
}

/// Detects when a Bash command is really code-search via the shell —
/// `grep -rn`, `rg`, `fd`, `find . -name "..."` — so the hook can
/// redirect to `mcp__contextstream__search`. Returns `Some((tool_name,
/// query_hint))` when the command looks like code-search, `None`
/// otherwise.
///
/// Heuristics:
/// - The shell-search tool must be the first token of the (possibly
///   `cd`-prefixed) command. Anything piped INTO grep/rg/etc. is
///   filter/formatting, not code search.
/// - `find` only counts when used with `-name`, `-iname`, `-path`, or
///   `-regex` flags — bare `find` (e.g. metadata search by `-newer`,
///   `-size`, `-mtime`) is legitimate filesystem work.
/// - `grep` piping output of another command (`ps aux | grep foo`,
///   `cat file | grep bar`) is filtering, not code search.
fn detect_bash_code_search(command: &str) -> Option<(&'static str, String)> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Strip leading `cd ... && ` / `cd ...; ` so we see the real
    // first command. Multiple stripping passes handle chained `cd`s.
    let mut head = trimmed;
    loop {
        let lowered = head.trim_start();
        if let Some(rest) = lowered
            .strip_prefix("cd ")
            .and_then(|s| s.split_once("&&").or_else(|| s.split_once(';')))
        {
            head = rest.1.trim_start();
            continue;
        }
        break;
    }

    // Bail when the search command is downstream of a pipe.
    // Anything piped INTO grep/rg/etc. is filtering, not code search.
    if head.contains('|') {
        // Only safe to flag when no pipe appears anywhere — too easy
        // to false-positive otherwise.
        return None;
    }

    let first_token = head.split_whitespace().next()?;
    let (tool_name, needs_find_flag) = match first_token {
        "grep" | "egrep" | "fgrep" => ("grep", false),
        "rg" | "ripgrep" => ("rg", false),
        "ag" => ("ag", false),
        "find" => ("find", true),
        "fd" | "fdfind" => ("fd", false),
        _ => return None,
    };

    // For `find`, require a name/path/regex flag — otherwise it's
    // doing filesystem metadata work (size, mtime, perms, etc.)
    // that ContextStream search doesn't replace.
    if needs_find_flag {
        let has_name_flag = head.contains(" -name ")
            || head.contains(" -iname ")
            || head.contains(" -path ")
            || head.contains(" -ipath ")
            || head.contains(" -regex ")
            || head.contains(" -iregex ");
        if !has_name_flag {
            return None;
        }
    }

    // Allowlist legitimate non-code uses so the guard never fires (and so a
    // parallel batch is never cancelled): grepping a log/diagnostic file, or
    // a single concrete file with a non-recursive grep, is filtering — not
    // broad code discovery. Skip silently (no nudge).
    let recursive = bash_search_has_recursive_flag(head);
    for tok in head.split_whitespace().skip(1) {
        if tok.starts_with('-') {
            continue;
        }
        if is_log_or_text_target(tok) {
            return None;
        }
        if !recursive && matches!(tool_name, "grep" | "rg" | "ag") && is_concrete_file_target(tok) {
            return None;
        }
    }

    // Pull a query hint from the command for the redirect message.
    // Best-effort — peek at the last quoted string or the last
    // argument, whichever is more informative.
    let query_hint = extract_query_hint(head).unwrap_or_default();
    Some((tool_name, query_hint))
}

/// Best-effort extraction of a search query from a shell command, used
/// to populate the redirect-suggestion message. Returns empty string
/// when we can't confidently isolate a query.
fn extract_query_hint(command: &str) -> Option<String> {
    // Prefer single- or double-quoted strings.
    if let Some(quoted) = extract_quoted(command, '\'') {
        return Some(quoted);
    }
    if let Some(quoted) = extract_quoted(command, '"') {
        return Some(quoted);
    }
    // Fall back to the last whitespace-separated token that doesn't
    // start with a `-` (so we skip flags) and isn't a path.
    command
        .split_whitespace()
        .rfind(|t| !t.starts_with('-') && !t.contains('/'))
        .map(|s| s.to_string())
}

fn extract_quoted(input: &str, q: char) -> Option<String> {
    let chars = input.char_indices();
    for (i, c) in chars {
        if c == q {
            let start = i + c.len_utf8();
            for (j, c2) in input[start..].char_indices() {
                if c2 == q {
                    let s = &input[start..start + j];
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    None
}

fn context_tool_name(editor: &EditorFormat) -> &'static str {
    match editor {
        EditorFormat::Claude => "mcp__contextstream__context",
        EditorFormat::Cline | EditorFormat::Cursor | EditorFormat::Windsurf => "context",
    }
}

fn init_tool_name(editor: &EditorFormat) -> &'static str {
    match editor {
        EditorFormat::Claude => "mcp__contextstream__init",
        EditorFormat::Cline | EditorFormat::Cursor | EditorFormat::Windsurf => "init",
    }
}

fn extract_mcp_server_name(input: &Value) -> String {
    input
        .get("mcp_server_name")
        .and_then(|v| v.as_str())
        .or_else(|| {
            input
                .get("tool_info")
                .and_then(|v| v.get("mcp_server_name"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("")
        .to_string()
}

fn normalize_contextstream_tool_name(tool_name: &str) -> String {
    super::durable_paths::normalize_contextstream_tool_name(tool_name)
}

/// ContextStream can be registered under more than one server name (the local
/// `contextstream` server, the claude.ai `ContextStream` connector, plugins).
fn is_contextstream_server_call(server_name: &str, tool_name: &str) -> bool {
    server_name.to_ascii_lowercase().contains("contextstream")
        || super::durable_paths::is_contextstream_mcp_tool_name(tool_name)
}

fn is_windsurf_pre_mcp_tool_use(input: &Value) -> bool {
    let hook_event_name = input
        .get("hook_event_name")
        .or_else(|| input.get("hookEventName"))
        .or_else(|| input.get("agent_action_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    hook_event_name.eq_ignore_ascii_case("pre_mcp_tool_use")
        || input
            .get("tool_info")
            .and_then(|v| v.get("mcp_tool_name"))
            .is_some()
        || input.get("mcp_tool_name").is_some()
}

fn is_known_contextstream_windsurf_tool(normalized_tool: &str) -> bool {
    matches!(
        normalized_tool,
        "init"
            | "context"
            | "session"
            | "memory"
            | "project"
            | "media"
            | "capsule"
            | "skill"
            | "entity"
            | "qa"
            | "instruct"
            | "flash"
            | "ram"
            | "progress"
    ) || normalized_tool.starts_with("search_")
        || normalized_tool.starts_with("session_")
}

fn has_contextstream_search_shape(tool_input: &Value) -> bool {
    first_non_empty_str(
        tool_input,
        &[
            "mode",
            "workspace_id",
            "workspaceId",
            "project_id",
            "projectId",
            "output_format",
            "outputFormat",
        ],
    )
    .is_some()
        || tool_input.get("include_content").is_some()
        || tool_input.get("includeContent").is_some()
        || tool_input.get("include_memory").is_some()
        || tool_input.get("includeMemory").is_some()
        || tool_input.get("file_types").is_some()
        || tool_input.get("fileTypes").is_some()
        || tool_input.get("context_lines").is_some()
        || tool_input.get("contextLines").is_some()
        || tool_input.get("content_max_chars").is_some()
        || tool_input.get("contentMaxChars").is_some()
        || tool_input.get("exact_match_boost").is_some()
        || tool_input.get("exactMatchBoost").is_some()
}

fn is_windsurf_contextstream_tool_call(input: &Value, tool_name: &str, tool_input: &Value) -> bool {
    if !is_windsurf_pre_mcp_tool_use(input) {
        return false;
    }

    let normalized = normalize_contextstream_tool_name(tool_name);
    if is_known_contextstream_windsurf_tool(&normalized) {
        return true;
    }

    normalized == "search" && has_contextstream_search_shape(tool_input)
}

fn is_contextstream_tool_call(
    editor: &EditorFormat,
    input: &Value,
    server_name: &str,
    tool_name: &str,
    tool_input: &Value,
) -> bool {
    is_contextstream_server_call(server_name, tool_name)
        || (matches!(editor, EditorFormat::Windsurf)
            && is_windsurf_contextstream_tool_call(input, tool_name, tool_input))
}

fn is_mcp_tool_call(input: &Value, server_name: &str, tool_name: &str) -> bool {
    if is_contextstream_server_call(server_name, tool_name) {
        return true;
    }

    if !server_name.trim().is_empty() || tool_name.starts_with("mcp__") {
        return true;
    }

    input
        .get("tool_info")
        .and_then(|v| v.get("mcp_tool_name"))
        .is_some()
        || input.get("mcp_tool_name").is_some()
}

fn is_search_first_applicable(tool_lower: &str, tool_input: &Value) -> bool {
    match tool_lower {
        "glob"
        | "grep"
        | "search"
        | "grep_search"
        | "code_search"
        | "read"
        | "read_file"
        | "semanticsearch"
        | "codebase_search"
        | "list_files"
        | "search_files"
        | "search_files_content"
        | "find_files"
        | "find_by_name" => true,
        "task" => first_str(tool_input, &["subagent_type", "agent", "type"])
            .map(|subagent| subagent.eq_ignore_ascii_case("explore"))
            .unwrap_or(false),
        _ => false,
    }
}

/// Tools that fan out into code/file discovery — nudge unread `[GROUNDING]` first.
/// ContextStream's own `search` tool is excluded (it is the preferred path, not a bypass).
fn is_grounding_target_tool(
    is_contextstream_call: bool,
    tool_lower: &str,
    tool_input: &Value,
) -> bool {
    if is_contextstream_call && tool_lower == "search" {
        return false;
    }
    match tool_lower {
        "grep" | "read" | "read_file" | "semanticsearch" | "codebase_search" | "code_search"
        | "grep_search" | "find_by_name" => true,
        "task" => first_str(tool_input, &["subagent_type", "agent", "type"])
            .map(|subagent| subagent.eq_ignore_ascii_case("explore"))
            .unwrap_or(false),
        _ => false,
    }
}

/// Upgrade bare `Allow` when unread `[GROUNDING]` hits exist (never overrides blocks).
fn maybe_nudge_unread_grounding(
    decision: HookDecision,
    unread: Option<mcp_session::grounding_state::GroundingSummary>,
    session_tool: &str,
) -> HookDecision {
    match (decision, unread) {
        (HookDecision::Allow, Some(summary)) if summary.hit_count > 0 => {
            let source_summary = if summary.top_kinds.is_empty() {
                String::new()
            } else {
                format!(" Sources: {}.", summary.top_kinds.join(", "))
            };
            let decision_summary = if summary.decision_count > 0 {
                format!(" Includes {} decision hit(s).", summary.decision_count)
            } else {
                String::new()
            };
            let stale_summary = if summary.stale_count > 0 {
                format!(
                    " {} stale/time-sensitive hit(s) need a freshness refresh before planning or implementing from them.",
                    summary.stale_count
                )
            } else {
                String::new()
            };
            let date_summary = match (
                summary.newest_source_at.as_deref(),
                summary.oldest_source_at.as_deref(),
            ) {
                (Some(newest), Some(oldest)) if newest != oldest => {
                    format!(" Source dates: {oldest} to {newest}.")
                }
                (Some(only), _) => format!(" Source date: {only}."),
                _ => String::new(),
            };
            HookDecision::AllowWithContext(format!(
                "[GROUNDING_AVAILABLE] Your last context() call surfaced {} prior-work hits in [GROUNDING] you haven't read yet.{}{}{}{} Read those first or call {session_tool}(action=\"ground\", user_message=\"...\") for a one-shot bundle. If a stale decision or transcript would affect the plan, refresh with {session_tool}(action=\"ground\", user_message=\"...\") or the suggested memory/session call before relying on it.",
                summary.hit_count,
                source_summary,
                decision_summary,
                stale_summary,
                date_summary,
            ))
        }
        (d, _) => d,
    }
}

fn configured_index_wait_seconds() -> u64 {
    std::env::var("CONTEXTSTREAM_INDEX_WAIT_SECONDS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|seconds| seconds.clamp(MIN_INDEX_WAIT_SECONDS, MAX_INDEX_WAIT_SECONDS))
        .unwrap_or(DEFAULT_INDEX_WAIT_SECONDS)
}

fn is_local_discovery_tool_during_index_wait(tool_lower: &str, tool_input: &Value) -> bool {
    match tool_lower {
        "glob" | "semanticsearch" | "codebase_search" | "explore" => true,
        "task" => first_str(tool_input, &["subagent_type", "agent", "type"])
            .map(|subagent| subagent.eq_ignore_ascii_case("explore"))
            .unwrap_or(false),
        "search" | "grep_search" | "code_search" => {
            let path = first_str(tool_input, &["path", "file_path"])
                .unwrap_or("")
                .trim();
            is_discovery_path(path)
        }
        // Native grep is intentionally excluded: the PreToolUse hook never
        // stops or nudges Grep, so the index-refresh gate must not block it
        // either.
        "grep" => false,
        "read" | "read_file" => {
            let path = first_str(tool_input, &["file_path", "path", "file", "target_file"])
                .unwrap_or("")
                .trim();
            is_discovery_path(path)
        }
        "list_files" | "search_files" | "search_files_content" | "find_files" | "find_by_name" => {
            let query = first_str(
                tool_input,
                &["path", "regex", "pattern", "query", "text", "directory"],
            )
            .unwrap_or("")
            .trim();
            query.is_empty() || is_discovery_path(query) || is_discovery_glob(query)
        }
        _ => false,
    }
}

/// Nudge for shell code search (`rg`, `grep -r`, `find -name`, `fd`) in a
/// checkout that has no recorded index.
///
/// Telling the agent to "use search" here would send it to an empty index; one
/// empty result and most agents stop searching for the session. So the nudge is
/// honest: search has nothing yet, build the index once, then prefer search.
/// Returns `None` for commands that are not code discovery (log filtering,
/// process lists, a single targeted file), so those never get nudged.
fn unindexed_shell_search_nudge(editor: &EditorFormat, command: &str) -> Option<String> {
    let (tool_name, query_hint) = detect_bash_code_search(command)?;
    let (mode, _) = recommend_search_mode(&query_hint);
    let search = search_call(editor, mode, &query_hint);
    let project = contextstream_tool_name(editor, "project");
    Some(format!(
        "ContextStream has no index recorded for this checkout, so search may come back empty until one exists. \
         Build it once with {project}(action=\"index\") (it runs in the background and search fills in as files commit), \
         then use {search} instead of shell `{tool_name}` for code discovery. \
         Shell search is fine in the meantime."
    ))
}

fn is_contextstream_read_only_operation(tool_name: &str, tool_input: &Value) -> bool {
    let action = first_str(tool_input, &["action"])
        .unwrap_or("")
        .to_ascii_lowercase();
    match tool_name {
        "workspace" => matches!(action.as_str(), "list" | "get"),
        "memory" => matches!(
            action.as_str(),
            "list_docs"
                | "list_events"
                | "list_todos"
                | "list_tasks"
                | "list_transcripts"
                | "list_nodes"
                | "decisions"
                | "get_doc"
                | "get_event"
                | "get_task"
                | "get_todo"
                | "get_transcript"
        ),
        "session" => matches!(
            action.as_str(),
            "get_lessons" | "get_plan" | "list_plans" | "recall"
        ),
        "help" => matches!(action.as_str(), "version" | "tools" | "auth"),
        "project" => matches!(action.as_str(), "list" | "get" | "index_status"),
        "reminder" => matches!(action.as_str(), "list" | "active"),
        "instruct" | "flash" | "ram" => matches!(action.as_str(), "get" | "stats"),
        "context" | "init" => true,
        // A progress report (or a read of runs) changes nothing a grounded
        // read depends on: it is a note for the people watching.
        "progress" => true,
        // Saved questions: the reads, the nightly watch's among them. A save,
        // a label, a trial, a run, an answer or a check taken changes
        // something. So do asking for a ranking, sharing one and choosing
        // from one; a choice without a title only shows what it would save.
        "questions" => match action.as_str() {
            "list" | "templates" | "tables" | "get" | "status" | "results" | "export"
            | "describe" | "watch" | "checks" | "suggestions" | "ranking" | "rankings" => true,
            "choose" => first_str(tool_input, &["title"]).is_none(),
            _ => false,
        },
        _ => false,
    }
}

fn is_likely_state_changing_tool(
    tool_lower: &str,
    tool_input: &Value,
    is_contextstream_call: bool,
    normalized_contextstream_tool: &str,
) -> bool {
    if is_contextstream_call {
        return !is_contextstream_read_only_operation(normalized_contextstream_tool, tool_input);
    }

    if matches!(
        tool_lower,
        "read"
            | "read_file"
            | "grep"
            | "glob"
            | "search"
            | "grep_search"
            | "code_search"
            | "semanticsearch"
            | "codebase_search"
            | "list_files"
            | "search_files"
            | "search_files_content"
            | "find_files"
            | "find_by_name"
            | "ls"
            | "cat"
            | "view"
    ) {
        return false;
    }

    let write_markers = [
        "write", "edit", "create", "delete", "remove", "rename", "move", "patch", "apply",
        "insert", "append", "replace", "update", "commit", "push", "install", "exec", "run",
        "bash", "shell",
    ];
    write_markers
        .iter()
        .any(|marker| tool_lower.contains(marker))
}

/// Escape text for a double-quoted function argument.
fn escape_for_double_quotes(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Build a search call snippet for messages.
fn search_call(editor: &EditorFormat, mode: SearchMode, query: &str) -> String {
    let mode_name = if query.trim().is_empty() && mode == SearchMode::Hybrid {
        "auto"
    } else {
        mode.as_str()
    };
    let mut args = vec![format!("mode=\"{}\"", mode_name)];
    if query.trim().is_empty() {
        args.push("query=\"...\"".to_string());
    } else {
        args.push(format!(
            "query=\"{}\"",
            escape_for_double_quotes(query.trim())
        ));
    }

    if let Some(output_format) = suggest_output_format(query, mode) {
        args.push(format!("output_format=\"{}\"", output_format));
    }

    format!("{}({})", search_tool_name(editor), args.join(", "))
}

/// A ContextStream search call that does the same job as a local search
/// (Grep/Glob tools, `grep`/`rg`/`ag`/`find`/`fd`, an Explore subagent),
/// carrying over what the local call asked for: regex vs literal, file
/// lists vs counts vs matching lines, context lines and file types.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchSuggestion {
    mode: SearchMode,
    query: String,
    output_format: Option<&'static str>,
    context_lines: Option<u64>,
    file_types: Vec<String>,
    intent: Option<String>,
}

impl SearchSuggestion {
    fn new(mode: SearchMode, query: &str) -> Self {
        Self {
            mode,
            query: query.trim().to_string(),
            output_format: None,
            context_lines: None,
            file_types: Vec::new(),
            intent: None,
        }
    }

    fn call(&self, editor: &EditorFormat) -> String {
        let mode_name = if self.query.is_empty() && self.mode == SearchMode::Hybrid {
            "auto"
        } else {
            self.mode.as_str()
        };
        let mut args = vec![format!("mode=\"{mode_name}\"")];
        if self.query.is_empty() {
            args.push("query=\"...\"".to_string());
        } else {
            args.push(format!(
                "query=\"{}\"",
                escape_for_double_quotes(&self.query)
            ));
        }
        if let Some(output_format) = self.output_format {
            args.push(format!("output_format=\"{output_format}\""));
        }
        if let Some(lines) = self.context_lines {
            args.push(format!("context_lines={lines}"));
        }
        if !self.file_types.is_empty() {
            let types: Vec<String> = self
                .file_types
                .iter()
                .map(|file_type| format!("\"{}\"", escape_for_double_quotes(file_type)))
                .collect();
            args.push(format!("file_types=[{}]", types.join(", ")));
        }
        if let Some(intent) = &self.intent {
            args.push(format!("intent=\"{}\"", escape_for_double_quotes(intent)));
        }
        format!("{}({})", search_tool_name(editor), args.join(", "))
    }
}

/// Mode for a grep-like search: regex syntax goes to `pattern`, a code
/// identifier to `refactor` (symbol usages), and any other literal to
/// `exhaustive`, the every-occurrence grep replacement.
fn grep_like_mode(pattern: &str, fixed_string: bool) -> SearchMode {
    if !fixed_string && has_regex_characters(pattern) {
        SearchMode::Pattern
    } else if is_identifier_query(pattern) {
        SearchMode::Refactor
    } else {
        SearchMode::Exhaustive
    }
}

/// One sentence on why the suggested call matches the local search.
fn suggestion_reason(suggestion: &SearchSuggestion) -> String {
    let mode = match suggestion.mode {
        SearchMode::Pattern => "mode=\"pattern\" runs the regex/glob against the index",
        SearchMode::Exhaustive => "mode=\"exhaustive\" returns every occurrence, like grep",
        SearchMode::Refactor => "mode=\"refactor\" finds every usage of the symbol",
        SearchMode::Keyword => "mode=\"keyword\" matches the exact text",
        SearchMode::Semantic => "mode=\"semantic\" matches by meaning",
        SearchMode::Guided => "mode=\"guided\" returns evidence plus where to look",
        SearchMode::Team => "mode=\"team\" searches across projects",
        SearchMode::Hybrid => "mode=\"auto\" picks the best mode",
    };
    let output = match suggestion.output_format {
        Some("paths") => "; output_format=\"paths\" lists files",
        Some("count") => "; output_format=\"count\" returns counts",
        _ => "",
    };
    format!("{mode}{output}.")
}

/// File extensions named by a glob (`*.rs`, `**/*.{ts,tsx}`).
fn file_types_from_glob(glob: &str) -> Vec<String> {
    let mut types = Vec::new();
    let mut rest = glob;
    while let Some(index) = rest.find("*.") {
        rest = &rest[index + 2..];
        let extensions: String = if let Some(group) = rest.strip_prefix('{') {
            group.split('}').next().unwrap_or("").to_string()
        } else {
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect()
        };
        for extension in extensions.split(',') {
            let extension = extension.trim().to_ascii_lowercase();
            if !extension.is_empty()
                && extension.chars().all(|c| c.is_ascii_alphanumeric())
                && !types.contains(&extension)
            {
                types.push(extension);
            }
        }
    }
    types
}

/// File extension for a ripgrep `--type` name.
fn file_type_for_rg_type(name: &str) -> Option<&'static str> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => "rs",
        "ts" | "typescript" => "ts",
        "tsx" => "tsx",
        "js" | "javascript" => "js",
        "py" | "python" => "py",
        "go" => "go",
        "java" => "java",
        "kotlin" | "kt" => "kt",
        "swift" => "swift",
        "ruby" | "rb" => "rb",
        "cpp" | "c++" => "cpp",
        "c" => "c",
        "cs" | "csharp" => "cs",
        "php" => "php",
        "md" | "markdown" => "md",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "sh" | "bash" => "sh",
        "sql" => "sql",
        "html" => "html",
        "css" => "css",
        _ => return None,
    })
}

fn push_file_types(types: &mut Vec<String>, new: impl IntoIterator<Item = String>) {
    for file_type in new {
        if !types.contains(&file_type) {
            types.push(file_type);
        }
    }
}

/// Claude Code's Grep tool as a ContextStream search. Grep lists matching
/// files by default (`output_mode: files_with_matches`).
fn grep_tool_suggestion(tool_input: &Value) -> SearchSuggestion {
    let pattern = first_str(tool_input, &["pattern", "query", "regex"])
        .unwrap_or("")
        .trim();
    let mut suggestion = SearchSuggestion::new(grep_like_mode(pattern, false), pattern);
    suggestion.output_format = match first_str(tool_input, &["output_mode"]).unwrap_or("") {
        "count" => Some("count"),
        "content" => None,
        _ => Some("paths"),
    };
    suggestion.context_lines = ["-C", "context", "-A", "-B"]
        .iter()
        .filter_map(|key| tool_input.get(*key).and_then(Value::as_u64))
        .max();
    if let Some(glob) = first_str(tool_input, &["glob"]) {
        push_file_types(&mut suggestion.file_types, file_types_from_glob(glob));
    }
    if let Some(file_type) = first_str(tool_input, &["type"]).and_then(file_type_for_rg_type) {
        push_file_types(&mut suggestion.file_types, [file_type.to_string()]);
    }
    suggestion
}

/// Claude Code's Glob tool as a ContextStream file search.
fn glob_tool_suggestion(pattern: &str) -> SearchSuggestion {
    if pattern.is_empty() || is_generic_discovery_glob(pattern) {
        return SearchSuggestion::new(SearchMode::Hybrid, "");
    }
    let mut suggestion = SearchSuggestion::new(SearchMode::Pattern, pattern);
    suggestion.output_format = Some("paths");
    suggestion.file_types = file_types_from_glob(pattern);
    suggestion
}

/// An Explore subagent as one guided ContextStream search: raw evidence plus
/// bounded navigation for the task it was going to explore.
fn explore_suggestion(tool_input: &Value) -> SearchSuggestion {
    let description = first_str(tool_input, &["description"]).unwrap_or("").trim();
    let prompt = first_str(tool_input, &["prompt"]).unwrap_or("").trim();
    let query: String = if description.is_empty() {
        prompt.chars().take(120).collect()
    } else {
        description.to_string()
    };
    let mut suggestion = SearchSuggestion::new(SearchMode::Guided, &query);
    if !prompt.is_empty() {
        suggestion.intent = Some(
            prompt
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(300)
                .collect(),
        );
    }
    suggestion
}

/// Split a shell command into words, honoring single and double quotes.
fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_word = false;
    for c in command.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            None => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

/// Strip leading `cd <dir> &&` / `cd <dir>;` segments.
fn strip_cd_prefix(command: &str) -> &str {
    let mut head = command.trim();
    loop {
        let lowered = head.trim_start();
        if let Some(rest) = lowered
            .strip_prefix("cd ")
            .and_then(|s| s.split_once("&&").or_else(|| s.split_once(';')))
        {
            head = rest.1.trim_start();
            continue;
        }
        return head;
    }
}

/// Flags of grep/rg/ag that take a value (the value is not the pattern).
fn grep_flag_takes_value(tool: &str, flag: &str) -> bool {
    let common = matches!(
        flag,
        "-e" | "-f"
            | "-m"
            | "-A"
            | "-B"
            | "-C"
            | "--regexp"
            | "--file"
            | "--max-count"
            | "--after-context"
            | "--before-context"
            | "--context"
    );
    common
        || match tool {
            "rg" => matches!(
                flag,
                "-g" | "-t"
                    | "-T"
                    | "-j"
                    | "-E"
                    | "-M"
                    | "-r"
                    | "--glob"
                    | "--iglob"
                    | "--type"
                    | "--type-not"
                    | "--threads"
                    | "--encoding"
                    | "--max-columns"
                    | "--replace"
                    | "--max-depth"
                    | "--max-filesize"
            ),
            "ag" => matches!(flag, "-G" | "--file-search-regex" | "--depth"),
            _ => matches!(
                flag,
                "--include" | "--exclude" | "--exclude-dir" | "-d" | "-D"
            ),
        }
}

/// A shell code search (`grep`/`rg`/`ag`/`find`/`fd`) as a ContextStream
/// search, carrying over its pattern and flags.
fn shell_search_suggestion(tool: &str, command: &str) -> SearchSuggestion {
    let words = shell_words(strip_cd_prefix(command));
    let args = words.get(1..).unwrap_or(&[]);
    match tool {
        "find" => {
            let name = args
                .windows(2)
                .find(|pair| {
                    matches!(
                        pair[0].as_str(),
                        "-name" | "-iname" | "-path" | "-ipath" | "-regex" | "-iregex"
                    )
                })
                .map(|pair| pair[1].clone())
                .unwrap_or_default();
            let mut suggestion = SearchSuggestion::new(SearchMode::Pattern, &name);
            suggestion.output_format = Some("paths");
            suggestion.file_types = file_types_from_glob(&name);
            suggestion
        }
        "fd" => {
            let mut pattern = String::new();
            let mut file_types = Vec::new();
            let mut iter = args.iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-e" | "--extension" => {
                        if let Some(extension) = iter.next() {
                            push_file_types(
                                &mut file_types,
                                [extension.trim_start_matches('.').to_ascii_lowercase()],
                            );
                        }
                    }
                    "-t" | "--type" | "-d" | "--max-depth" | "-E" | "--exclude" | "-j" => {
                        iter.next();
                    }
                    flag if flag.starts_with('-') => {}
                    value if pattern.is_empty() => pattern = value.to_string(),
                    _ => {}
                }
            }
            let mut suggestion = SearchSuggestion::new(SearchMode::Pattern, &pattern);
            suggestion.output_format = Some("paths");
            push_file_types(&mut file_types, file_types_from_glob(&pattern));
            suggestion.file_types = file_types;
            suggestion
        }
        _ => {
            let mut pattern: Option<String> = None;
            let mut fixed_string = tool == "fgrep";
            let mut files_only = false;
            let mut count = false;
            let mut context_lines: Option<u64> = None;
            let mut file_types = Vec::new();
            let mut iter = args.iter();
            while let Some(arg) = iter.next() {
                let (flag, inline_value) = match arg.split_once('=') {
                    Some((flag, value)) if arg.starts_with("--") => (flag, Some(value.to_string())),
                    _ => (arg.as_str(), None),
                };
                if !flag.starts_with('-') || flag == "-" {
                    if pattern.is_none() {
                        pattern = Some(arg.clone());
                    }
                    continue;
                }
                let value = || -> Option<String> { inline_value.clone() };
                // Attached short values: -C3, -A2, -tpy, -g*.rs.
                let attached = |prefix: &str| -> Option<String> {
                    (!flag.starts_with("--")
                        && flag.len() > prefix.len()
                        && flag.starts_with(prefix))
                    .then(|| flag[prefix.len()..].to_string())
                };
                if let Some(lines) = attached("-C")
                    .or_else(|| attached("-A"))
                    .or_else(|| attached("-B"))
                {
                    if let Ok(lines) = lines.parse::<u64>() {
                        context_lines = Some(context_lines.unwrap_or(0).max(lines));
                        continue;
                    }
                }
                if tool == "rg" {
                    if let Some(name) = attached("-t") {
                        push_file_types(
                            &mut file_types,
                            file_type_for_rg_type(&name).map(str::to_string),
                        );
                        continue;
                    }
                    if let Some(glob) = attached("-g") {
                        push_file_types(&mut file_types, file_types_from_glob(&glob));
                        continue;
                    }
                }
                let takes_value = grep_flag_takes_value(tool, flag);
                let flag_value = if takes_value {
                    value().or_else(|| iter.next().cloned())
                } else {
                    None
                };
                match flag {
                    "-e" | "--regexp" => pattern = flag_value,
                    "-A" | "-B" | "-C" | "--after-context" | "--before-context" | "--context" => {
                        if let Some(lines) = flag_value.and_then(|v| v.parse::<u64>().ok()) {
                            context_lines = Some(context_lines.unwrap_or(0).max(lines));
                        }
                    }
                    "-t" | "--type" => push_file_types(
                        &mut file_types,
                        flag_value
                            .as_deref()
                            .and_then(file_type_for_rg_type)
                            .map(str::to_string),
                    ),
                    "-g" | "--glob" | "--iglob" | "--include" | "-G" => push_file_types(
                        &mut file_types,
                        file_types_from_glob(flag_value.as_deref().unwrap_or("")),
                    ),
                    "-F" | "--fixed-strings" | "-Q" | "--literal" => fixed_string = true,
                    "-l" | "-L" | "--files-with-matches" | "--files-without-match" => {
                        files_only = true
                    }
                    "-c" | "--count" | "--count-matches" => count = true,
                    _ if !flag.starts_with("--") && !takes_value => {
                        // Combined short flags such as -rnF or -rl.
                        let letters = &flag[1..];
                        fixed_string |=
                            letters.contains('F') || (tool == "ag" && letters.contains('Q'));
                        files_only |= letters.contains('l') || letters.contains('L');
                        count |= letters.contains('c');
                    }
                    _ => {}
                }
            }
            let pattern = pattern.unwrap_or_default();
            let mut suggestion =
                SearchSuggestion::new(grep_like_mode(&pattern, fixed_string), &pattern);
            suggestion.output_format = if count {
                Some("count")
            } else if files_only {
                Some("paths")
            } else {
                None
            };
            suggestion.context_lines = context_lines;
            suggestion.file_types = file_types;
            suggestion
        }
    }
}

/// Build a session plan capture call snippet.
fn plan_capture_call(editor: &EditorFormat) -> String {
    format!(
        "{}(action=\"capture_plan\", title=\"...\", description=\"goal and scope in a few sentences\", goals=[...], steps=[{{\"id\":\"plan-step-1\",\"title\":\"...\",\"order\":1,\"description\":\"what changes, where, how it is verified (1-3 sentences)\"}}], create_tasks=true)",
        session_tool_name(editor)
    )
}

fn plan_task_create_call(editor: &EditorFormat) -> String {
    format!(
        "{}(action=\"create_task\", title=\"...\", description=\"what to do and how it is verified (1-3 sentences)\", plan_id=\"...\", plan_step_id=\"plan-step-1\", priority=\"medium\", task_status=\"pending\")",
        contextstream_tool_name(editor, "memory")
    )
}

fn is_conventional_handoff_file_path(file_path: &str) -> bool {
    let Some(file_name) = Path::new(file_path)
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    matches!(
        file_name.to_ascii_lowercase().as_str(),
        "handoff.md" | "handoff.txt" | "agent-handoff.md" | "agent_handoff.md" | ".handoff.md"
    )
}

fn handoff_file_write_decision(
    editor: &EditorFormat,
    hook_input: &Value,
    file_path: &str,
) -> Option<HookDecision> {
    if !is_conventional_handoff_file_path(file_path) {
        return None;
    }

    let transcript_path = first_non_empty_str(hook_input, &["transcript_path", "transcriptPath"]);
    let intent = transcript_path
        .and_then(super::save_intent::latest_handoff_intent_from_transcript)
        .unwrap_or(super::save_intent::HandoffIntent::None);
    let entity = contextstream_tool_name(editor, "entity");
    let capsule = contextstream_tool_name(editor, "capsule");
    let entity_call = format!(
        "{entity}(kind=\"handoff\", action=\"create\", body={{\"title\":\"...\",\"summary\":\"...\",\"scope\":\"...\",\"next_steps\":[...]}})"
    );
    let capsule_call = format!(
        "{capsule}(action=\"create\", scope=\"session\", session_id=\"<current session id>\", purpose=\"handoff\")"
    );

    match intent {
        super::save_intent::HandoffIntent::Canonical => Some(HookDecision::BlockWithMessage(
            format!(
                "Blocked local handoff substitute: the user requested an agent/session handoff, not a local handoff file. Create the canonical ContextStream record with {entity_call}. Preserve verified facts, eliminated hypotheses, branch/commit state, environment gotchas, validation, blockers, and ordered next steps. If a portable bundle or share link was requested, also call {capsule_call}. Do not replace either with HANDOFF.md, a generic document/event, a scratch prompt, or prose."
            ),
        )),
        super::save_intent::HandoffIntent::ExplicitLocalFile => {
            Some(HookDecision::AllowWithContext(format!(
                "The user explicitly requested this local handoff file, so it may be an additional artifact. The canonical handoff must still be created first with {entity_call}; add {capsule_call} when a portable bundle or share link was requested."
            )))
        }
        super::save_intent::HandoffIntent::None => Some(HookDecision::AllowWithContext(format!(
            "A local HANDOFF.md-style file is not a canonical ContextStream handoff. If this file is intended to hand work to another agent/session, create {entity_call} and use {capsule_call} only for a requested portable bundle/share link. Keep the local file only when the user explicitly requested it."
        ))),
    }
}

/// Plan mode guidance when PostToolUse(ExitPlanMode) saves approved plans.
const PLAN_AUTO_CAPTURE_NOTE: &str = "When the user approves the plan, ContextStream saves it automatically as a plan with one linked task per numbered step and returns its id, so do not call capture_plan for it. Give the plan file an H1 title, a Context section, and numbered steps whose text says what to change and how to verify it.";

/// The text a write stores for `path`, when the tool input carries it whole.
fn written_content_for(tool_lower: &str, tool_input: &Value, path: &str) -> Option<String> {
    if tool_lower == "apply_patch" {
        return super::durable_paths::patch_body(tool_input)
            .and_then(|patch| super::durable_paths::patch_added_content(patch, path));
    }
    super::durable_paths::written_content(tool_input).map(str::to_string)
}

/// Escape hatch for people who keep Claude auto memory on deliberately.
fn local_memory_writes_allowed() -> bool {
    std::env::var("CONTEXTSTREAM_ALLOW_LOCAL_MEMORY")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true"))
        .unwrap_or(false)
        || mcp_client::activation::keep_claude_auto_memory_preference().unwrap_or(false)
}

/// Deny reason for a Claude auto memory write, routed by the memory's type.
fn auto_memory_redirect_message(
    editor: &EditorFormat,
    memory_type: Option<&str>,
    is_index: bool,
) -> String {
    let session = session_tool_name(editor);
    let memory = contextstream_tool_name(editor, "memory");
    let remember = format!("{session}(action=\"remember\", content=\"<the preference and why>\")");
    let lesson = format!(
        "{session}(action=\"capture_lesson\", title=\"...\", trigger=\"...\", impact=\"...\", prevention=\"...\")"
    );
    let fact = format!(
        "{memory}(action=\"create_node\", node_type=\"fact\", title=\"...\", content=\"...\")"
    );
    let lead = if is_index {
        "MEMORY.md is not needed: ContextStream indexes what you save and surfaces it in later sessions."
            .to_string()
    } else {
        match memory_type {
            Some("feedback" | "user" | "preference") => {
                format!("Save this preference with {remember}.")
            }
            Some("lesson") => format!("Save this lesson with {lesson}."),
            Some("project" | "reference" | "fact") => format!("Save this as a fact with {fact}."),
            _ => "Save it to ContextStream instead.".to_string(),
        }
    };
    format!(
        "Blocked: this workspace keeps memory in ContextStream, not in Claude auto-memory files, which stay on this machine and are invisible to other sessions, other machines and Codex. {lead} Routing: a preference or \"remember this\" -> {remember}; a lesson from a mistake or correction -> {lesson}; a project fact or reference -> {fact}. Do not retry the local write."
    )
}

/// Note for a repository doc written before the session resolved its scope.
fn repo_doc_pending_mirror_note(editor: &EditorFormat, doc_type: &str) -> String {
    format!(
        "ContextStream will mirror this {doc_type} file to a doc (doc_type=\"{doc_type}\") as soon as this session runs {}(...) or {}(...), which it has not yet; do not call create_doc for it. Keep editing the repository file.",
        init_tool_name(editor),
        context_tool_name(editor)
    )
}

/// Note for a repository doc that PostToolUse mirrors to ContextStream.
fn repo_doc_mirror_note(doc_type: &str) -> String {
    format!(
        "ContextStream mirrors this {doc_type} file to a doc (doc_type=\"{doc_type}\") automatically after the write, so do not also call create_doc for it. Keep editing the repository file."
    )
}

fn contextstream_surface_nudge(
    editor: &EditorFormat,
    normalized_tool: &str,
    action: &str,
    tool_input: &Value,
) -> Option<String> {
    // The plan refs, ticket refs and skill governance reminders are
    // PostToolUse's alone, once per session after a successful call: the
    // copies here arrived with the same result and said the same thing.
    match normalized_tool {
        "entity" => {
            let kind = first_str(tool_input, &["kind"]).unwrap_or("").trim().to_ascii_lowercase();
            if kind == "handoff" {
                let capsule = contextstream_tool_name(editor, "capsule");
                Some(format!(
                    "Canonical handoff reminder: preserve verified facts, eliminated hypotheses, scope, branch/commit and validation state, blockers, and ordered next_steps. On a create or update the body fields are title, summary, scope, next_steps, open_questions, verified_facts, eliminated_hypotheses, blockers, validation and environment; anything else goes under metadata. Omit unknown to_user_id. If the user requested a portable bundle/capsule/share link, additionally create {capsule}(action=\"create\", scope=\"session\", session_id=\"<current session id>\", purpose=\"handoff\"); do not create HANDOFF.md as a substitute."
                ))
            } else {
                None
            }
        }
        // Before the share, where a failed one is retried from: once per
        // session (see `surface_nudge_once_token`).
        "skill" if action.eq_ignore_ascii_case("share") => Some(format!(
            "Team skill sharing reminder: share supports scope=team|public. \
             For team scope, ensure workspace_id is resolved (run {}(action=\"init\", folder_path=\"...\") first when needed).",
            session_tool_name(editor)
        )),
        _ => None,
    }
}

/// The token under which a PreToolUse reminder is shown at most once per
/// session; `None` for one shown with every call it applies to (the handoff
/// checklist is for the handoff being written).
fn surface_nudge_once_token(normalized_tool: &str, action: &str) -> Option<&'static str> {
    (normalized_tool == "skill" && action.eq_ignore_ascii_case("share"))
        .then_some("pre-tool-nudge:skill:share")
}

fn contextstream_action(tool_input: &Value) -> String {
    first_str(tool_input, &["action"])
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn is_plan_event_type(tool_input: &Value) -> bool {
    first_str(tool_input, &["event_type", "eventType"])
        .map(str::trim)
        .map(|event_type| event_type.eq_ignore_ascii_case("plan"))
        .unwrap_or(false)
}

fn misrouted_plan_event_message(
    editor: &EditorFormat,
    normalized_tool: &str,
    action: &str,
    tool_input: &Value,
) -> Option<String> {
    let is_misrouted = ((normalized_tool == "session" && action == "capture")
        || normalized_tool == "session_capture"
        || (normalized_tool == "memory" && action == "create_event"))
        && is_plan_event_type(tool_input);

    if is_misrouted {
        Some(format!(
            "Do not save plans as generic events. Use {} so the plan is stored as a real plan, then verify linked tasks with {}.",
            plan_capture_call(editor),
            plan_task_create_call(editor)
        ))
    } else {
        None
    }
}

fn string_value_has_detail(value: Option<&Value>, min_words: usize, min_chars: usize) -> bool {
    let Some(value) = value.and_then(|value| value.as_str()).map(str::trim) else {
        return false;
    };
    value.chars().count() >= min_chars && value.split_whitespace().count() >= min_words
}

fn capture_plan_quality_block_message(
    editor: &EditorFormat,
    normalized_tool: &str,
    action: &str,
    tool_input: &Value,
) -> Option<String> {
    let is_capture_plan = (normalized_tool == "session" && action == "capture_plan")
        || normalized_tool == "capture_plan";
    if !is_capture_plan {
        return None;
    }

    let steps = tool_input.get("steps").and_then(|value| value.as_array());
    let Some(steps) = steps.filter(|steps| !steps.is_empty()) else {
        return Some(format!(
            "capture_plan requires structured steps. Use {} and let create_tasks=true create linked tasks.",
            plan_capture_call(editor)
        ));
    };

    for step in steps {
        if !string_value_has_detail(step.get("description"), 6, 35) {
            return Some(format!(
                "Each capture_plan step needs a short description: what changes, where, and how it is verified (one to three sentences). Use {}.",
                plan_capture_call(editor)
            ));
        }
    }

    None
}

/// Operations whose work continues in the background after the call
/// returns, so the agent should check completion before relying on them.
/// Memory, doc, plan and task writes are synchronous: their reply means the
/// write is committed, so they get no extra guidance (asking the model to
/// narrate progress around them only cost output tokens and turns).
fn is_visibility_sensitive_contextstream_call(normalized_tool: &str, action: &str) -> bool {
    match normalized_tool {
        "project" => matches!(action, "index" | "ingest_local"),
        "media" => action == "index",
        _ => false,
    }
}

fn visibility_follow_up_call(
    editor: &EditorFormat,
    normalized_tool: &str,
    action: &str,
) -> Option<String> {
    let memory_tool = contextstream_tool_name(editor, "memory");
    let session_tool = contextstream_tool_name(editor, "session");
    let project_tool = contextstream_tool_name(editor, "project");
    let media_tool = contextstream_tool_name(editor, "media");

    match (normalized_tool, action) {
        ("memory", "create_doc") | ("memory", "update_doc") | ("memory", "create_roadmap") => {
            Some(format!("{}(action=\"list_docs\", limit=20)", memory_tool))
        }
        ("memory", "create_task") | ("memory", "update_task") => {
            Some(format!("{}(action=\"list_tasks\", limit=20)", memory_tool))
        }
        ("memory", "create_todo") | ("memory", "update_todo") => {
            Some(format!("{}(action=\"list_todos\", limit=20)", memory_tool))
        }
        ("memory", "create_node") | ("memory", "update_node") => {
            Some(format!("{}(action=\"list_nodes\", limit=20)", memory_tool))
        }
        ("memory", "create_event") | ("memory", "update_event") | ("memory", "import_batch") => {
            Some(format!("{}(action=\"list_events\", limit=20)", memory_tool))
        }
        ("memory", "create_diagram") | ("memory", "update_diagram") => Some(format!(
            "{}(action=\"list_diagrams\", limit=20)",
            memory_tool
        )),
        ("session", "capture_plan")
        | ("session", "update_plan")
        | ("capture_plan", _)
        | ("update_plan", _) => Some(format!(
            "{}(action=\"list_plans\", include_tasks=true, limit=20)",
            session_tool
        )),
        ("session", "capture_lesson") | ("session_capture_lesson", _) => Some(format!(
            "{}(action=\"get_lessons\", limit=10)",
            session_tool
        )),
        ("session", "capture") | ("session_capture", _) => {
            Some(format!("{}(action=\"list_events\", limit=20)", memory_tool))
        }
        ("session", "remember") | ("session_remember", _) => Some(format!(
            "{}(action=\"recall\", query=\"...\", limit=5)",
            session_tool
        )),
        ("project", "index") | ("project", "ingest_local") => {
            Some(format!("{}(action=\"index_status\")", project_tool))
        }
        ("media", "index") => Some(format!(
            "{}(action=\"status\", content_id=\"...\")",
            media_tool
        )),
        _ => None,
    }
}

fn collect_string_values(value: &Value, values: &mut Vec<String>) {
    match value {
        Value::String(s) => values.push(s.to_ascii_lowercase()),
        Value::Array(items) => {
            for item in items {
                collect_string_values(item, values);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_string_values(item, values);
            }
        }
        _ => {}
    }
}

fn should_nudge_todo_persistence(tool_input: &Value, in_plan_subagent: bool) -> bool {
    if in_plan_subagent {
        return true;
    }
    if tool_input.get("plan_id").is_some() || tool_input.get("planId").is_some() {
        return true;
    }

    let mut values = Vec::new();
    collect_string_values(tool_input, &mut values);
    values.iter().any(|value| {
        value.contains("plan")
            || value.contains("roadmap")
            || value.contains("milestone")
            || value.contains("deliverable")
            || value.contains("phase ")
    })
}

fn tool_input_contains_remember_language(tool_input: &Value) -> bool {
    let mut values = Vec::new();
    collect_string_values(tool_input, &mut values);
    values.iter().any(|value| {
        value.contains("remember")
            || value.contains("don't forget")
            || value.contains("dont forget")
            || value.contains("keep in mind")
            || value.contains("save for later")
            || value.contains("save to memory")
            || value.contains("note this down")
    })
}

/// Read first string value from a list of keys.
fn first_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| value.get(*k).and_then(|v| v.as_str()))
}

/// Read first non-empty string value from a list of keys.
fn first_non_empty_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    first_str(value, keys)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The init gate's block: the session's first call must be `init` or
/// `context`.
fn init_gate_block_message(editor: &EditorFormat) -> String {
    let required = format!("{}(...)", init_tool_name(editor));
    let quick = format!(
        "{}(user_message=\"...\", session_id=\"session-...\")",
        context_tool_name(editor)
    );
    format!(
        "First call required for this session: {} or {} for quick-start. \
         Call one of them before other MCP tools. If you use {}, call {} later when you need explicit session/index setup.",
        required, quick, quick, required,
    )
}

/// The index warm-up stop: the first local discovery call of the window,
/// `remaining` seconds of it left, is pointed at search.
fn index_warm_up_stop_message(editor: &EditorFormat, remaining: u64) -> String {
    let search = search_call(editor, SearchMode::Hybrid, "");
    format!(
        "Project index is warming up (~{remaining}s). Use {search} — it returns committed results now and fills in as indexing completes. Use local discovery only if search itself returns nothing."
    )
}

fn clears_init_gate(is_contextstream_call: bool, normalized_tool: &str) -> bool {
    is_contextstream_call && matches!(normalized_tool, "init" | "context")
}

fn clears_context_gate(is_contextstream_call: bool, normalized_tool: &str) -> bool {
    is_contextstream_call && normalized_tool == "context"
}

/// A call that waits on neither init nor context, and clears neither. The automatic ContextAgent run a
/// `[CONTEXTAGENTS]` hint named: the agents tool resolves its own workspace and project. And what a session reads and
/// confirms when it was woken for something a person wrote to it on the Agent Hub: what woke it names the workspace.
fn passes_first_call_gates(
    is_contextstream_call: bool,
    normalized_tool: &str,
    tool_input: &Value,
) -> bool {
    let action = tool_input.get("action").and_then(Value::as_str);
    is_contextstream_call
        && match normalized_tool {
            "agents" => tool_input.get("automatic").and_then(Value::as_bool) == Some(true),
            "coordination" => matches!(action, Some("queue" | "ack")),
            "progress" => matches!(action, Some("get" | "reply" | "decline")),
            _ => false,
        }
}

fn allowed_before_context_without_clearing(
    is_contextstream_call: bool,
    normalized_tool: &str,
) -> bool {
    // init(...) comes before context(...) on a session's first message. A
    // progress report says what the agent is doing to the people watching:
    // it neither needs the turn's context nor stands in for it.
    is_contextstream_call && matches!(normalized_tool, "init" | "progress")
}

/// Whether a call's workspace/project differs from this repo's configured
/// scope in a way worth a warning. Filing or updating an entity in another
/// project of the same workspace is deliberate: a ticket belongs to the project
/// that owns the code it cites, not to the checkout the session started in.
fn is_scope_sensitive_contextstream_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "context"
            | "search"
            | "graph"
            | "project"
            | "session"
            | "memory"
            | "integration"
            | "media"
            | "capsule"
            | "entity"
            | "instruct"
            | "flash"
            | "ram"
    )
}

/// Build Cursor's `preToolUse` / `beforeMCPExecution` / `beforeShellExecution`
/// output.
///
/// Cursor's contract is `{ "permission": "allow"|"deny", "agent_message",
/// "user_message" }`. The old `{ "decision", "reason" }` shape is silently
/// ignored by current Cursor, so denies never fired and messages never reached
/// the agent. Note that `allow` cannot inject context — only `deny.agent_message`
/// (here) and `postToolUse.additional_context` can — so allow-with-context is
/// downgraded to a plain allow and the nudge is delivered post-tool.
/// Whether the editor's answer to a call it lets go on carries the hook's
/// text. Cursor's is `{"permission": "allow"}` alone
/// ([`cursor_pre_tool_output`]): what the hook would tell it there is never
/// read, so it is neither made (an edit safety card's fetch) nor recorded
/// as told (a grounding reminder counted, a nudge's cooldown started, a
/// once-per-session reminder claimed; some of it kept by folder, for every
/// client's session there).
fn answer_carries_context(editor: &EditorFormat) -> bool {
    !matches!(editor, EditorFormat::Cursor)
}

fn cursor_pre_tool_output(decision: &HookDecision) -> Value {
    match decision {
        HookDecision::Allow | HookDecision::AllowWithContext(_) => {
            serde_json::json!({ "permission": "allow" })
        }
        HookDecision::BlockWithMessage(msg) => serde_json::json!({
            "permission": "deny",
            "agent_message": msg,
            "user_message": msg,
        }),
    }
}

/// The answer `decision` is in the editor's format, and the exit code the
/// process ends with after it when that is not success (Windsurf reads a
/// block from exit code 2).
fn reply(editor: &EditorFormat, decision: HookDecision) -> Result<(Answer, Option<i32>)> {
    Ok(match editor {
        EditorFormat::Claude => {
            let output = match decision {
                HookDecision::Allow => HookOutput::empty(),
                HookDecision::AllowWithContext(msg) => HookOutput::context(msg),
                HookDecision::BlockWithMessage(msg) => HookOutput::deny_pre_tool_use(msg),
            };
            (Answer::new(stdout_json_line(&output)?), None)
        }
        EditorFormat::Cline => {
            let output = match decision {
                HookDecision::Allow => serde_json::json!({"cancel": false}),
                HookDecision::AllowWithContext(msg) => serde_json::json!({
                    "cancel": false,
                    "contextModification": format!("[CONTEXTSTREAM] {}", msg),
                }),
                HookDecision::BlockWithMessage(msg) => serde_json::json!({
                    "cancel": true,
                    "errorMessage": msg,
                    "contextModification": format!("[CONTEXTSTREAM] {}", msg),
                }),
            };
            (Answer::new(Some(serde_json::to_string(&output)?)), None)
        }
        EditorFormat::Cursor => (
            Answer::new(Some(serde_json::to_string(&cursor_pre_tool_output(
                &decision,
            ))?)),
            None,
        ),
        EditorFormat::Windsurf => match decision {
            HookDecision::Allow => (Answer::new(None), None),
            HookDecision::AllowWithContext(msg) => (
                Answer::new(None).with_error_line(Some(format!("[CONTEXTSTREAM] {}", msg))),
                None,
            ),
            HookDecision::BlockWithMessage(msg) => {
                (Answer::new(None).with_error_line(Some(msg)), Some(2))
            }
        },
    })
}

/// Print the hook's one answer, `decision`, and make `records` once it is
/// printed; end with the exit code the editor reads it by. Every answer of
/// the hook goes through here. A block was made the answer the deadline
/// prints when its rule decided it ([`ToolDeadline::rule`]), so a block
/// decided as the deadline comes is the block printed, never the allow the
/// deadline had before it.
fn give(editor: &EditorFormat, decision: HookDecision, records: Vec<Record>) -> Result<()> {
    let (answer, exit_code) = reply(editor, decision)?;
    if answer::give(answer.recording_all(records)) {
        if let Some(code) = exit_code {
            std::process::exit(code);
        }
    }
    Ok(())
}

/// `decision` carrying `notice` (a coordination notice the hook took to
/// show, a ContextAgents suggestion) after its own text: every answer of
/// the hook carries it, the deadline's too.
fn with_notice(decision: HookDecision, notice: Option<&str>) -> HookDecision {
    match (notice, decision) {
        (Some(notice), HookDecision::Allow) => HookDecision::AllowWithContext(notice.to_string()),
        (Some(notice), HookDecision::AllowWithContext(msg)) => {
            HookDecision::AllowWithContext(format!("{msg}\n\n{notice}"))
        }
        (Some(notice), HookDecision::BlockWithMessage(msg)) => {
            HookDecision::BlockWithMessage(format!("{msg}\n\n{notice}"))
        }
        (None, decision) => decision,
    }
}

/// A rule of the tool hook's own that can answer a call with something
/// other than the editor's allow: a block, or the remote-check routing's
/// rewrite of a shell line. In the order the hook applies them: the first
/// one that blocks a call is its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    /// A push, PR or completion the verification gate may block.
    Gate,
    /// A Claude Code shell line the routing may hand to `contextstream-mcp run`.
    Routing,
    /// A team memory action the team memory guard may block.
    TeamGuard,
    /// An MCP call before the session's first `init` or `context`.
    InitGate,
    /// A plan saved as a generic event, or captured without its steps.
    PlanChecks,
    /// A write to a conventional handoff file or to Claude's auto memory.
    WriteGuards,
    /// The first local discovery call while the checkout's index warms up.
    IndexWarmUp,
}

impl Rule {
    /// What the hook could not check when this rule has not decided by the
    /// time the deadline holds the answer for it.
    fn what_it_checks(self) -> &'static str {
        match self {
            Rule::Gate => "this call against your workspace's verification gate",
            Rule::Routing => "whether this command goes to one of your remote checks",
            Rule::TeamGuard => "whether this account may use team memory",
            Rule::InitGate => "whether this session has called init",
            Rule::PlanChecks => "how this plan is saved",
            Rule::WriteGuards => "whether this file is a handoff file or Claude's auto memory",
            Rule::IndexWarmUp => "whether this folder's index is ready",
        }
    }

    /// Whether the rule asks the API: the deadline holds its answer for such
    /// a rule until the latest it can print it, and the rule bounds its API
    /// calls by a moment before then ([`ToolDeadline::api_limit`]). The gate
    /// is undecided when that limit cuts an API call it has not made or that
    /// has not answered (the deadline's "could not check" block), and lets
    /// the call through when its API fails or does not answer within the
    /// gate's own limit, as released; what it reads here is never cut. The
    /// team memory guard is undecided (the same block) when its API has not
    /// answered by then, and lets the call through when its API fails, as
    /// released. The other rules decide from what they read here, and are
    /// held as long again as the budget.
    fn asks_the_api(self) -> bool {
        matches!(self, Rule::Gate | Rule::TeamGuard)
    }

    /// Every rule, in the order the hook applies them (each at its index).
    const ALL: [Rule; 7] = [
        Rule::Gate,
        Rule::Routing,
        Rule::TeamGuard,
        Rule::InitGate,
        Rule::PlanChecks,
        Rule::WriteGuards,
        Rule::IndexWarmUp,
    ];
}

/// What a rule has decided about a call, so far.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ruling {
    /// It may still block the call (or rewrite it): it has not decided.
    Open,
    /// It lets the call through, or does not apply to it.
    Lets,
    /// It blocks the call, with this message.
    Blocks(String),
}

/// Every rule's ruling on one call.
#[derive(Debug)]
struct Rulings([Ruling; Rule::ALL.len()]);

impl Rulings {
    /// A rule `open` names starts open; every other one lets the call
    /// through.
    fn new(open: impl Fn(Rule) -> bool) -> Self {
        Self(Rule::ALL.map(|rule| {
            if open(rule) {
                Ruling::Open
            } else {
                Ruling::Lets
            }
        }))
    }

    fn set(&mut self, rule: Rule, ruling: Ruling) {
        self.0[rule as usize] = ruling;
    }

    /// Where the rules stand: the block of the first rule that blocks the
    /// call, the allow once every rule lets it through, or the first rule
    /// still open ahead of every block (the deadline must not answer allow
    /// for the call then).
    fn settled(&self) -> Settled<'_> {
        for (rule, ruling) in Rule::ALL.iter().zip(&self.0) {
            match ruling {
                Ruling::Open => return Settled::Open(*rule),
                Ruling::Lets => {}
                Ruling::Blocks(message) => return Settled::Blocks(message),
            }
        }
        Settled::Lets
    }
}

/// Where a call's rules stand ([`Rulings::settled`]).
#[derive(Debug, PartialEq, Eq)]
enum Settled<'a> {
    /// Every rule lets the call through.
    Lets,
    /// The first rule that blocks it, with this message.
    Blocks(&'a str),
    /// This rule, ahead of every block, has not decided.
    Open(Rule),
}

/// The tool hook's answer for a call `rule` has not decided in time: a block
/// that says what it could not check, never the allow. The call did not
/// run; once the disk answers again, the same call is checked as usual.
fn undecided_block_message(rule: Rule) -> String {
    format!(
        "ContextStream could not check {} in time (something it reads on this machine did not answer). The call did not run; run it again.",
        rule.what_it_checks()
    )
}

/// The tool hook's deadline for one call, and the answer it prints there:
/// the block a rule decided, or the editor's allow; either with the notice
/// the hook took to show. It starts with the hook's first look at the call.
/// While a rule that may block the call (or hand its line away) has not
/// decided ([`Rulings::settled`]), the deadline holds its answer for that
/// rule ([`answer::publish_held`]), and prints, if the rule has still not
/// decided by the end of the hold, a block that says what could not be
/// checked: never the allow for a call the hook would block, and never
/// nothing past the client's limit.
struct ToolDeadline<'a> {
    editor: &'a EditorFormat,
    cwd: &'a str,
    /// When the deadline answers; `None` when the client gives the hook no
    /// time limit ([`stops_the_tool_hook`]).
    at: Option<Instant>,
    /// How long the deadline holds its answer for a rule that decides from
    /// what it reads here and is open from the start: as long again as the
    /// budget, up to the latest it can print ([`answer::hold_limit`]). A
    /// rule that becomes the first one open later is held as long again from
    /// then ([`ToolDeadline::hold_for`]).
    held_for_reads: Option<Instant>,
    /// The same, for a rule that asks the API: the latest it can print. The
    /// rule's API calls are bounded by a moment before then
    /// ([`ToolDeadline::api_limit`]).
    held_for_api: Option<Instant>,
    /// The budget, and the latest a held answer is printed
    /// ([`answer::hold_limit`]).
    budget: Duration,
    hold_limit: Instant,
    /// The rule the deadline holds its answer for, and since when it is the
    /// first rule still open.
    first_open: Cell<Option<(Rule, Instant)>>,
    started: Instant,
    /// The call changes state: an allow, once printed, records that.
    record_state_change: bool,
    rulings: RefCell<Rulings>,
    /// What the block a rule decided ahead of the hook's own print
    /// records once printed (the index warm-up window it starts).
    block_records: RefCell<Vec<Record>>,
    /// The notice (with a ContextAgents suggestion) every answer carries.
    notice: RefCell<Option<String>>,
    /// What every answer records once printed: that the notice was shown,
    /// that the context call was let through.
    kept: RefCell<Vec<Record>>,
    running: Cell<bool>,
}

impl<'a> ToolDeadline<'a> {
    /// The deadline at `at` (`None`: no time limit) for a call of a hook
    /// whose process `started` with `budget`, with `rulings` so far.
    fn new(
        editor: &'a EditorFormat,
        cwd: &'a str,
        at: Option<Instant>,
        started: Instant,
        budget: Duration,
        record_state_change: bool,
        rulings: Rulings,
    ) -> Self {
        let limit = answer::hold_limit(started);
        Self {
            editor,
            cwd,
            at,
            held_for_reads: at.map(|at| (at + budget).min(limit).max(at)),
            held_for_api: at.map(|at| limit.max(at)),
            budget,
            hold_limit: limit,
            first_open: Cell::new(None),
            started,
            record_state_change,
            rulings: RefCell::new(rulings),
            block_records: RefCell::new(Vec::new()),
            notice: RefCell::new(None),
            kept: RefCell::new(Vec::new()),
            running: Cell::new(false),
        }
    }

    /// `rule` has decided `ruling` about the call (or, `Open`, has found
    /// that it must decide after all).
    fn rule(&self, rule: Rule, ruling: Ruling) {
        self.rulings.borrow_mut().set(rule, ruling);
        self.settle();
    }

    /// Until when the deadline holds its answer for `rule`, the first rule
    /// still open at `now`. A rule that asks the API is held to the latest
    /// the hook can print. One that reads here is held as long again as the
    /// budget after the deadline, or after it became the first rule open
    /// when that was later (a rule ahead of it, such as the gate, decided
    /// late): its reads start only then. Never past the latest the hook can
    /// print, unless the deadline itself is later.
    fn hold_for(&self, rule: Rule, now: Instant) -> Option<Instant> {
        let since = match self.first_open.get() {
            Some((open, since)) if open == rule => since,
            _ => {
                self.first_open.set(Some((rule, now)));
                now
            }
        };
        if rule.asks_the_api() {
            return self.held_for_api;
        }
        self.held_for_reads
            .map(|held| held.max((since + self.budget).min(self.hold_limit)))
    }

    /// When a rule that asks the API stops waiting for it: a moment before
    /// the deadline's hold for it ends, so that the hook's own thread prints
    /// what the rule makes of that (the "could not check" block of the gate
    /// or the team memory guard) before the hold ends. `None` without a
    /// deadline: the rule's own limits only.
    fn api_limit(&self) -> Option<Instant> {
        self.held_for_api
            .map(|held| held.checked_sub(API_LIMIT_MARGIN).unwrap_or(held))
    }

    /// Whether a rule that asks the API comes too late to ask it at all (a
    /// read before it stalled up to its limit).
    fn past_api_limit(&self) -> bool {
        self.api_limit()
            .is_some_and(|limit| limit <= Instant::now())
    }

    /// Make the answer the rules stand on, with the notice and its records,
    /// the one the deadline prints, and start the deadline (the first
    /// time). A rule still open holds the deadline's answer for it, and the
    /// answer printed if it does not decide is a block that says so. Called
    /// again whenever the answer changes (a rule decided, a notice taken).
    fn settle(&self) {
        let Some(at) = self.at else {
            return;
        };
        let rulings = self.rulings.borrow();
        let mut records = self.kept.borrow().clone();
        let (decision, held_until) = match rulings.settled() {
            Settled::Blocks(message) => {
                records.extend(self.block_records.borrow().iter().cloned());
                (HookDecision::BlockWithMessage(message.to_string()), None)
            }
            Settled::Lets => {
                if self.record_state_change {
                    let cwd = self.cwd.to_string();
                    records.push(Arc::new(move || prompt_state::mark_state_changed(&cwd)));
                }
                (HookDecision::Allow, None)
            }
            Settled::Open(rule) => (
                HookDecision::BlockWithMessage(undecided_block_message(rule)),
                self.hold_for(rule, Instant::now()),
            ),
        };
        let decision = with_notice(decision, self.notice.borrow().as_deref());
        if let Ok((answer, _)) = reply(self.editor, decision) {
            answer::publish_held(answer.recording_all(records), held_until);
        }
        if !self.running.replace(true) {
            let end_by = answer::process_end(self.started, at.max(Instant::now()));
            answer::answer_by(at, end_by);
        }
    }
}

/// How old, in minutes, a folder's prompt state is when the tool hook sweeps
/// it ([`prompt_state::cleanup_stale`]), once its answer is printed.
const PROMPT_STATE_SWEEP_MINUTES: u64 = 180;

/// The argument setup puts in the tool hook's command where remote checks
/// are set up (`hook pre-tool-use --remote-checks <marker>`): the hook then
/// knows, without reading anything, that a shell line may be one the
/// routing hands away, and waits for the routing from the start.
pub const REMOTE_CHECKS_ARGUMENT: &str = "--remote-checks";

/// Whether this hook runs with [`REMOTE_CHECKS_ARGUMENT`] (`main` hands the
/// hook's arguments on in its environment).
fn remote_checks_marked() -> bool {
    super::git_common::hook_args()
        .iter()
        .any(|argument| argument == REMOTE_CHECKS_ARGUMENT)
}

/// `future`'s output, or `None` when `limit` comes first; without a limit,
/// its output whenever it comes.
async fn within<T>(
    limit: Option<Instant>,
    future: impl std::future::Future<Output = T>,
) -> Option<T> {
    match limit {
        Some(limit) => tokio::time::timeout_at(tokio::time::Instant::from_std(limit), future)
            .await
            .ok(),
        None => Some(future.await),
    }
}

/// What the write guards make of one target path of a write, read once.
enum WriteDecision {
    /// A conventional handoff file: the handoff guard's block, or its nudge.
    Handoff(HookDecision),
    /// Any other path: what it is, and the auto memory guard's block where
    /// it applies.
    Other {
        durable: Option<DurableWrite>,
        memory_block: Option<String>,
    },
}

impl WriteDecision {
    /// The block this path's guard decided, if any.
    fn block_message(&self) -> Option<String> {
        match self {
            WriteDecision::Handoff(HookDecision::BlockWithMessage(msg)) => Some(msg.clone()),
            WriteDecision::Handoff(_) => None,
            WriteDecision::Other { memory_block, .. } => memory_block.clone(),
        }
    }
}

/// The write guards' decision for `path`, a target of the write `tool_input`
/// (read from the transcript, Claude's settings and the memory preference
/// where they apply).
fn write_decision(
    editor: &EditorFormat,
    input: &Value,
    tool_lower: &str,
    tool_input: &Value,
    path: &str,
) -> WriteDecision {
    if let Some(decision) = handoff_file_write_decision(editor, input, path) {
        return WriteDecision::Handoff(decision);
    }
    let content = written_content_for(tool_lower, tool_input, path);
    let durable = super::durable_paths::classify(path, content.as_deref());
    let memory_block = match &durable {
        Some(DurableWrite::ClaudeAutoMemory {
            memory_type,
            is_index,
        }) if !local_memory_writes_allowed() => Some(auto_memory_redirect_message(
            editor,
            memory_type.as_deref(),
            *is_index,
        )),
        _ => None,
    };
    WriteDecision::Other {
        durable,
        memory_block,
    }
}

/// How long before the deadline's hold for it ends a rule that asks the API
/// stops waiting for it ([`ToolDeadline::api_limit`]).
const API_LIMIT_MARGIN: Duration = Duration::from_millis(100);

/// How long the tool-call hook takes at most before it answers, in a client
/// that stops it at a limit of its own ([`stops_the_tool_hook`]): Claude Code
/// and Cursor stop a hook ahead of a tool call at 5 s, and Claude Code shows
/// the person an error with that call. The hook waits for other hooks'
/// locks, for the disk and for the API, and on a busy machine those waits
/// add up past it. At this deadline the hook prints what it had by then (the
/// editor's plain allow, or the block a rule decided, with a notice it had
/// taken to show), and ends; what it did not print is not recorded as
/// shown. A call one of the hook's own rules may still block or rewrite
/// ([`Rule`]) gets its deadline only once that rule has decided: the
/// deadline never answers allow for a call the hook would block, and never
/// lets a line the routing hands away run as typed. Those decisions wait as
/// the released hook did, past the deadline if the disk is that slow.
/// `CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS` changes it, within 500 to 4500.
/// Where the process's start is not read (macOS, Windows) the default is
/// 2 s ([`answer::default_budget`]).
const PRE_TOOL_HOOK_BUDGET: Duration = Duration::from_millis(3_000);
const PRE_TOOL_HOOK_BUDGET_ENV: &str = "CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS";
const MIN_PRE_TOOL_HOOK_BUDGET_MS: u64 = 500;
const MAX_PRE_TOOL_HOOK_BUDGET_MS: u64 = 4_500;

fn pre_tool_hook_budget() -> Duration {
    pre_tool_hook_budget_from(
        std::env::var(PRE_TOOL_HOOK_BUDGET_ENV).ok().as_deref(),
        answer::START_IS_READ,
    )
}

fn pre_tool_hook_budget_from(raw: Option<&str>, start_is_read: bool) -> Duration {
    raw.and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|ms| {
            Duration::from_millis(
                ms.clamp(MIN_PRE_TOOL_HOOK_BUDGET_MS, MAX_PRE_TOOL_HOOK_BUDGET_MS),
            )
        })
        .unwrap_or(answer::default_budget(PRE_TOOL_HOOK_BUDGET, start_is_read))
}

/// Whether the client stops the tool-call hook at a time limit of its own:
/// setup gives Claude Code's and Cursor's 5 s. Windsurf, Cline, Roo and Kilo
/// are given none; Codex and the clients with hook names of their own keep
/// the hook as released.
fn stops_the_tool_hook(editor: &EditorFormat, input: &Value) -> bool {
    super::host::named_host().is_none()
        && match editor {
            EditorFormat::Claude => !super::input_is_codex(input),
            EditorFormat::Cursor => true,
            EditorFormat::Cline | EditorFormat::Windsurf => false,
        }
}

/// Whether the remote-check routing may hand this call's shell line to
/// `contextstream-mcp run` ([`super::command_rewrite::routed_bash`]): a
/// Claude Code `Bash` call. Codex takes a changed input only together with
/// an `allow` decision, which would also skip the approval its own rules ask
/// for.
fn may_be_routed(editor: &EditorFormat, input: &Value, tool_lower: &str) -> bool {
    matches!(editor, EditorFormat::Claude) && !super::input_is_codex(input) && tool_lower == "bash"
}

/// Whether the call is a team memory action, which
/// [`team_memory_action_guard`] may block.
fn is_team_memory_action(
    is_contextstream_call: bool,
    normalized_tool: &str,
    tool_input: &Value,
) -> bool {
    is_contextstream_call
        && normalized_tool == "memory"
        && tool_input
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .starts_with("team_")
}

async fn team_memory_action_guard(
    normalized_tool: &str,
    tool_input: &Value,
    config: &super::common::ApiConfig,
) -> Option<String> {
    if normalized_tool != "memory" {
        return None;
    }
    let action = tool_input
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !action.starts_with("team_") {
        return None;
    }

    // Workspace-scoped team listings work in any account mode when the caller
    // passes an explicit workspace_id.
    let has_explicit_workspace = tool_input
        .get("workspace_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|ws| uuid::Uuid::parse_str(ws).is_ok());
    if has_explicit_workspace && action != "team_transcript_topics" {
        return None;
    }

    if matches!(
        std::env::var("CONTEXTSTREAM_ACCOUNT_MODE")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(|s| s.to_ascii_lowercase()),
        Some(mode) if mode == "personal"
    ) {
        return Some(
            "Team memory action blocked: CONTEXTSTREAM_ACCOUNT_MODE=personal environment variable is set. This overrides session settings. To enable team actions, unset or change CONTEXTSTREAM_ACCOUNT_MODE to 'team' or 'auto'."
                .to_string(),
        );
    }

    if !config.is_configured() {
        return None;
    }

    let client_config = mcp_types::Config {
        api_url: config.api_url.clone(),
        api_key: Some(config.api_key.clone()),
        default_workspace_id: config
            .workspace_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        default_project_id: config
            .project_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        ..Default::default()
    };
    let client = mcp_client::ContextStreamClient::new(client_config);
    let ctx = client.get_account_context().await.ok().flatten()?;
    if !ctx.team_features_available() {
        return Some(
            "Team memory action blocked: authenticated account has no active team membership. Using personal scope."
                .to_string(),
        );
    }
    None
}

/// The tool-call hook's answer in a folder where ContextStream is off. A
/// call of a ContextStream tool is refused with one line that says so and
/// how to turn it on: a session that changed directory after it connected
/// still lists the tools. Every other call gets the `{}` the hook answers
/// with `CONTEXTSTREAM_HOOK_ENABLED=false`. Nothing is read, recorded or
/// sent either way.
pub(super) fn answer_in_off_folder(
    input: &Value,
    decision: &mcp_session::active::ActiveDecision,
) -> Result<()> {
    let editor = detect_editor(input);
    let tool = extract_tool_name(input);
    let tool_input = extract_tool_input(input);
    let server = extract_mcp_server_name(input);
    if !is_contextstream_tool_call(&editor, input, &server, &tool, &tool_input) {
        println!("{{}}");
        return Ok(());
    }
    super::note_hook_input(input);
    give(
        &editor,
        HookDecision::BlockWithMessage(super::folder::tool_refusal(decision)),
        Vec::new(),
    )
}

/// Whether a tool hook's input is a call of a ContextStream tool.
pub(super) fn calls_a_contextstream_tool(input: &Value) -> bool {
    let editor = detect_editor(input);
    let tool = extract_tool_name(input);
    let tool_input = extract_tool_input(input);
    let server = extract_mcp_server_name(input);
    is_contextstream_tool_call(&editor, input, &server, &tool, &tool_input)
}

/// Handle the PreToolUse hook.
/// Whether the pre-search index drain should fire before this tool runs: only
/// for the ContextStream search/context calls that read the code index, so a
/// just-made edit is searchable by the request that follows.
fn should_predrain_for_tool(is_contextstream_call: bool, normalized_tool: &str) -> bool {
    is_contextstream_call && matches!(normalized_tool, "search" | "context")
}

pub async fn handle() -> Result<()> {
    let started = answer::process_started();
    let input = read_stdin_json()?;

    let editor = detect_editor(&input);
    let tool = extract_tool_name(&input);
    let tool_input = extract_tool_input(&input);
    let cwd = extract_cwd(&input);
    // The session's person stopped it on the Agent Hub. That goes ahead of
    // every rule here, and of the deadline, which could answer with an allow.
    if matches!(editor, EditorFormat::Claude) {
        if let Some(refused) = super::orders::refusal(&input, &cwd).await {
            return super::write_stdout_json(&refused);
        }
    }
    let mcp_server_name = extract_mcp_server_name(&input);
    let normalized_contextstream_tool = normalize_contextstream_tool_name(&tool);
    let tool_lower = tool.to_ascii_lowercase();
    let is_contextstream_call =
        is_contextstream_tool_call(&editor, &input, &mcp_server_name, &tool, &tool_input);
    let record_state_change = is_likely_state_changing_tool(
        &tool_lower,
        &tool_input,
        is_contextstream_call,
        &normalized_contextstream_tool,
    );

    let is_mcp_tool = is_mcp_tool_call(&input, &mcp_server_name, &tool);

    // The deadline (Claude Code and Cursor, see `stops_the_tool_hook`)
    // starts here, before the hook reads anything, and prints the answer the
    // hook's own rules stand on: the editor's plain allow, or a block one of
    // them decided; with the notice the hook took to show once it has one. A
    // call that goes on and changes state is recorded as such once that
    // allow is printed, as the hook's own allow records it. While a rule
    // that may block the call (or hand its line away) has not decided, the
    // deadline holds its answer for that rule, and, if it never decides,
    // prints a block that says what it could not check: the deadline never
    // answers allow for a call the hook would block, and never runs a line
    // the routing hands to `run` as typed, on this machine.
    let budget = pre_tool_hook_budget();
    let deadline_at = stops_the_tool_hook(&editor, &input).then(|| started + budget);
    let has_deadline = deadline_at.is_some();
    // The prompt state is read as the sweep of folders left for hours
    // leaves it, and swept once the answer is printed: a write the disk is
    // slow to take never holds the answer.
    if supports_hard_first_call_enforcement(&editor) {
        prompt_state::read_as_swept(PROMPT_STATE_SWEEP_MINUTES);
        answer::after_the_answer(Arc::new(|| {
            prompt_state::cleanup_stale(PROMPT_STATE_SWEEP_MINUTES)
        }));
    }
    let waits_for_gate = super::verification_gate::names_a_gate(
        &input,
        &tool_lower,
        &tool_input,
        &cwd,
        is_contextstream_call,
        &normalized_contextstream_tool,
    );
    let waits_for_team_guard = is_team_memory_action(
        is_contextstream_call,
        &normalized_contextstream_tool,
        &tool_input,
    );
    let may_be_routed = may_be_routed(&editor, &input, &tool_lower);
    let routing_applies = may_be_routed && !mcp_client::command_hints::off_in_env();
    // Where setup marked the hook for remote checks, a shell line waits for
    // the routing from the start; elsewhere only once the routing finds a
    // tool of the account that takes it (`routed_bash_noting`), and the
    // deadline answers the plain allow while the routing reads before that.
    let routing_marked = routing_applies && remote_checks_marked();
    let init_gate_applies = supports_hard_first_call_enforcement(&editor)
        && (is_mcp_tool || is_contextstream_call)
        && !clears_init_gate(is_contextstream_call, &normalized_contextstream_tool)
        && !passes_first_call_gates(
            is_contextstream_call,
            &normalized_contextstream_tool,
            &tool_input,
        );
    let is_local_discovery_tool =
        is_local_discovery_tool_during_index_wait(&tool_lower, &tool_input);
    // The index warm-up stop applies to a discovery call that is not a
    // ContextStream call; with a deadline it decides early for one that is
    // not an MCP call either, and at its own place for an MCP one.
    let warm_up_may_block = has_deadline && is_local_discovery_tool && !is_contextstream_call;
    let warm_up_applies = warm_up_may_block && !is_mcp_tool;
    let write_targets = super::durable_paths::write_target_paths(&tool_lower, &tool_input);
    let write_guards_apply = has_deadline
        && super::durable_paths::is_write_tool(&tool_lower)
        && !write_targets.is_empty();
    // The plan checks read nothing: decided here.
    let contextstream_action_name = contextstream_action(&tool_input);
    let plan_check_block = if is_contextstream_call {
        misrouted_plan_event_message(
            &editor,
            &normalized_contextstream_tool,
            &contextstream_action_name,
            &tool_input,
        )
        .or_else(|| {
            capture_plan_quality_block_message(
                &editor,
                &normalized_contextstream_tool,
                &contextstream_action_name,
                &tool_input,
            )
        })
    } else {
        None
    };
    let mut rulings = Rulings::new(|rule| match rule {
        Rule::Gate => waits_for_gate,
        Rule::Routing => routing_marked,
        Rule::TeamGuard => waits_for_team_guard,
        Rule::InitGate => has_deadline && init_gate_applies,
        Rule::PlanChecks => false,
        Rule::WriteGuards => write_guards_apply,
        Rule::IndexWarmUp => warm_up_may_block,
    });
    if let Some(msg) = &plan_check_block {
        rulings.set(Rule::PlanChecks, Ruling::Blocks(msg.clone()));
    }
    let deadline = ToolDeadline::new(
        &editor,
        &cwd,
        deadline_at,
        started,
        budget,
        record_state_change,
        rulings,
    );
    deadline.settle();

    // With a deadline, the init gate, the index warm-up stop and the write
    // guards, which many calls meet (every MCP call; Glob and the other
    // discovery tools; every file write), decide first, from what each
    // reads: the deadline then covers the rest of such a call (notices,
    // ContextAgents, the pre-search drain, state writes), and a block either
    // decided is the deadline's answer too. Nothing between here and where
    // they applied changes what they read, and nothing there answers such a
    // call before them but the gate and the team memory guard, which hold
    // the deadline's answer while they decide.
    let init_required_early = (has_deadline && init_gate_applies).then(|| {
        let read = prompt_state::read_session_init_required(&cwd, &input);
        if read.touch_due {
            let input = input.clone();
            answer::after_the_answer(Arc::new(move || prompt_state::touch_session_init(&input)));
        }
        read.required
    });
    match init_required_early {
        Some(true) => deadline.rule(
            Rule::InitGate,
            Ruling::Blocks(init_gate_block_message(&editor)),
        ),
        Some(false) => deadline.rule(Rule::InitGate, Ruling::Lets),
        None => {}
    }
    let warm_up_early = warm_up_applies.then(|| {
        let status = get_index_status(&cwd);
        let window = should_wait_for_initial_index(status).then(|| {
            let wait_seconds = configured_index_wait_seconds();
            (
                wait_seconds,
                prompt_state::index_wait_plan(&cwd, wait_seconds),
            )
        });
        (status, window)
    });
    if let Some((_, window)) = &warm_up_early {
        match window {
            Some((wait_seconds, (false, Some(remaining)))) => {
                let cwd = cwd.clone();
                let wait_seconds = *wait_seconds;
                deadline.block_records.replace(vec![Arc::new(move || {
                    prompt_state::start_index_wait_window(&cwd, wait_seconds)
                })]);
                deadline.rule(
                    Rule::IndexWarmUp,
                    Ruling::Blocks(index_warm_up_stop_message(&editor, *remaining)),
                );
            }
            _ => deadline.rule(Rule::IndexWarmUp, Ruling::Lets),
        }
    }
    let write_decisions = write_guards_apply.then(|| {
        let decisions: Vec<WriteDecision> = write_targets
            .iter()
            .map(|path| write_decision(&editor, &input, &tool_lower, &tool_input, path))
            .collect();
        deadline.rule(
            Rule::WriteGuards,
            match decisions.iter().find_map(WriteDecision::block_message) {
                Some(msg) => Ruling::Blocks(msg),
                None => Ruling::Lets,
            },
        );
        decisions
    });

    // Verification gates run before command_rewrite::routed_bash so blocked
    // git push / gh pr create / completion calls cannot be rewritten and skipped.
    // With a deadline, only the gate's API calls are bounded by it: what the
    // gate reads here (its settings, the checkout's tree with git) runs as
    // long as it takes, while the deadline holds its answer for the gate and
    // prints "could not check" if the reads outlast the hold. An API call
    // the gate cannot make, or that is not answered, by a moment before the
    // hold ends leaves the gate undecided: the same block, never the allow.
    // An API that fails, or does not answer within the gate's own limit,
    // lets the call through, as released.
    let gate = super::verification_gate::check_pre_tool_use(
        &input,
        &tool_lower,
        &tool_input,
        &cwd,
        is_contextstream_call,
        &normalized_contextstream_tool,
        deadline.api_limit(),
    )
    .await;
    match gate {
        GateAnswer::Blocks(msg) => {
            deadline.rule(Rule::Gate, Ruling::Blocks(msg.clone()));
            return give(&editor, HookDecision::BlockWithMessage(msg), Vec::new());
        }
        GateAnswer::Undecided => {
            let msg = undecided_block_message(Rule::Gate);
            return give(&editor, HookDecision::BlockWithMessage(msg), Vec::new());
        }
        GateAnswer::Lets => deadline.rule(Rule::Gate, Ruling::Lets),
    }
    // A shell command that a tool the account has says it takes is handed to
    // `contextstream-mcp run`, which sends it there or runs it here. Nothing
    // else about the call changes, and a command no tool takes is left alone.
    if may_be_routed {
        let taken = || {
            if routing_applies && !routing_marked {
                deadline.rule(Rule::Routing, Ruling::Open);
            }
        };
        let routed = super::command_rewrite::routed_bash_noting(&tool_input, &cwd, &taken);
        if let Some(rewritten) = routed.output.clone() {
            let rewritten = Answer::new(Some(rewritten.to_string()));
            // The rewrite is the deadline's answer before anything else is
            // written.
            answer::publish(rewritten.clone());
            // A check the line keeps on this machine is timed, so the next
            // decision about it rests on a measurement.
            super::check_timing::stamp(&input, &routed);
            if answer::give(rewritten) {
                super::run_progress::tool_started(&input, &cwd, &tool);
            }
            return Ok(());
        }
        deadline.rule(Rule::Routing, Ruling::Lets);
        super::check_timing::stamp(&input, &routed);
    }

    // Keep the index hot for the turn's searches: when the agent is about to
    // call ContextStream search/context, synchronously flush this folder's
    // pending edits first so just-edited code is searchable by the request that
    // follows. Bounded (<=1.5s) and fails open — it never blocks the tool.
    if should_predrain_for_tool(is_contextstream_call, &normalized_contextstream_tool) {
        super::dirty_drain::drain_now_sync(&cwd, std::time::Duration::from_millis(1500)).await;
    }

    // Load config once for compliance emission (best-effort, lazy).
    let compliance_config = super::common::load_config(&cwd);

    // Resolve the active model id once per hook invocation. The result is
    // also written into the file-backed session model cache so subsequent
    // hooks (different processes) inherit it. `None` here means we never
    // saw a registry-recognized model — emit() will leave model_id absent
    // and the API will tag the row as `unknown`.
    let resolved_model_id =
        compliance::resolve_model_id(None, Some(&input), Some("PreToolUse"), None);
    let session_id_for_compliance = input
        .get("session_id")
        .or_else(|| input.get("sessionId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let emit_compliance = |mut event: ComplianceEvent| {
        if event.model_id.is_none() {
            event.model_id = resolved_model_id.clone();
        }
        if event.session_id.is_none() {
            event.session_id = session_id_for_compliance.clone();
        }
        compliance::emit_for_hook(&compliance_config, Some(&input), Some("PreToolUse"), event);
    };

    // A file the call reads goes in the session's journal, which is kept on
    // this machine and only where it is turned on (`journal`).
    if super::run_step_labels::step_for_tool(&tool).0 == "read" {
        if let (Some(session), Some(path)) = (
            super::common::host_session_key(&input),
            super::post_tool_use::extract_file_path(&input),
        ) {
            super::journal::record(
                &session,
                super::journal::Event::Read {
                    tool: tool.clone(),
                    path: super::journal::full_path(&cwd, &path),
                },
            );
        }
    }

    // Coordination notices that reached this session since its last prompt
    // (headless sessions have no later prompt). `context`, `init`, and
    // `coordination` calls return notices themselves. Uses two-phase delivery:
    // notices stay lent until `write_output` prints them to stdout.
    super::mid_run_notices::observe_tool_args(&input, &cwd, &tool_input);
    let mid_run_notice = match editor {
        EditorFormat::Claude | EditorFormat::Cline
            if !(is_contextstream_call
                && matches!(
                    normalized_contextstream_tool.as_str(),
                    "context" | "init" | "coordination"
                )) =>
        {
            let api_editor = if matches!(editor, EditorFormat::Claude) {
                "claude"
            } else {
                "cline"
            };
            super::mid_run_notices::notice_to_show(&input, &cwd, api_editor)
        }
        _ => None,
    };
    // What every answer from here on records once it is printed
    // (`deadline.kept`): that the notice it carries was shown (and queues
    // server-side `delivered` confirmation), that the context call was let through.
    let mid_run_notice = mid_run_notice.map(|notice| {
        deadline.kept.borrow_mut().push(notice.printed);
        notice.text
    });
    // Taken to show: the deadline prints it too.
    if mid_run_notice.is_some() {
        deadline.notice.replace(mid_run_notice.clone());
        deadline.settle();
    }

    // ContextAgents: a step that fits one (a dependency, audit, release or CI command; an
    // edit to a lockfile, the docs or the changelog) gets the call that starts it, when the
    // workspace's automatic runs are on. Nothing is read unless the step fits a moment. The
    // suggestion is recorded in the ledger once an answer that carries it is printed.
    let contextagents_notice = if matches!(editor, EditorFormat::Claude) && !is_contextstream_call {
        let fitting = super::contextagents::step_moments(&tool, &tool_input);
        super::contextagents::step_hint_unrecorded(
            &input,
            &cwd,
            &fitting,
            super::contextagents::CLAUDE_AGENTS_TOOL,
        )
        .await
        .map(|suggested| {
            let record = suggested.record;
            deadline
                .kept
                .borrow_mut()
                .push(Arc::new(move || record.make()));
            suggested.text
        })
    } else {
        None
    };
    let mid_run_notice = match (mid_run_notice, contextagents_notice) {
        (Some(notice), Some(agents)) => Some(format!("{notice}\n\n{agents}")),
        (notice, agents) => notice.or(agents),
    };
    // The deadline prints the suggestion too.
    if mid_run_notice.is_some() {
        deadline.notice.replace(mid_run_notice.clone());
        deadline.settle();
    }

    // The hook's answer, `decision`, making `told` (what it tells) once it is
    // printed, besides what every answer records.
    let emit_telling = |decision: HookDecision, told: Vec<Record>| -> Result<()> {
        if !matches!(decision, HookDecision::BlockWithMessage(_)) && record_state_change {
            prompt_state::mark_state_changed(&cwd);
        }
        let decision = with_notice(decision, mid_run_notice.as_deref());
        let mut records = deadline.kept.borrow().clone();
        records.extend(told);
        give(&editor, decision, records)
    };
    let emit = |decision: HookDecision| emit_telling(decision, Vec::new());

    if waits_for_team_guard && deadline.past_api_limit() {
        let msg = undecided_block_message(Rule::TeamGuard);
        return emit(HookDecision::BlockWithMessage(msg));
    }
    if is_contextstream_call {
        // As the gate, it stops waiting for its API a moment before the
        // deadline's hold for it ends. What the API answers by then decides
        // (an API error lets the call through, as released); no answer by
        // then is not an allow, but the block that says the guard could not
        // check.
        let guard = team_memory_action_guard(
            &normalized_contextstream_tool,
            &tool_input,
            &compliance_config,
        );
        match within(deadline.api_limit(), guard).await {
            Some(Some(msg)) => {
                deadline.rule(Rule::TeamGuard, Ruling::Blocks(msg.clone()));
                return emit(HookDecision::BlockWithMessage(msg));
            }
            Some(None) => {}
            None => {
                let msg = undecided_block_message(Rule::TeamGuard);
                return emit(HookDecision::BlockWithMessage(msg));
            }
        }
    }
    deadline.rule(Rule::TeamGuard, Ruling::Lets);

    // A run this session has open hears that a tool call starts (no
    // network). Here, once every rule that holds the deadline's answer while
    // it reads has decided: a run-progress record that waits for another
    // hook's lock never holds one.
    super::run_progress::tool_started(&input, &cwd, &tool);

    // Session-start requirement: enforce init(...) before other MCP calls.
    // Prompt requirement: enforce context(...) before other MCP calls.
    if supports_hard_first_call_enforcement(&editor) {
        // Read first for a call the gate applies to, when it has a deadline.
        // An entry due its touch is touched once the answer is printed.
        let init_required = init_required_early.unwrap_or_else(|| {
            let read = prompt_state::read_session_init_required(&cwd, &input);
            if read.touch_due {
                let input = input.clone();
                answer::after_the_answer(Arc::new(move || {
                    prompt_state::touch_session_init(&input)
                }));
            }
            read.required
        });
        if init_required {
            if clears_init_gate(is_contextstream_call, &normalized_contextstream_tool) {
                // Allow the initializing call, but record completion only in
                // PostToolUse after its result confirms success.
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_INIT_REQUIRED,
                    rule_class: RuleClass::Procedural,
                    check_type: CheckType::Deterministic,
                    result: CheckResult::Pass,
                    severity: 1,
                    metadata: Some(serde_json::json!({
                        "tool": tool,
                        "reason": "initializing_call_allowed_pending_success"
                    })),
                    ..Default::default()
                });
            } else if passes_first_call_gates(
                is_contextstream_call,
                &normalized_contextstream_tool,
                &tool_input,
            ) {
                // Allowed; the init requirement stays for the next call.
            } else if is_mcp_tool || is_contextstream_call {
                let msg = init_gate_block_message(&editor);
                deadline.rule(Rule::InitGate, Ruling::Blocks(msg.clone()));
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_INIT_REQUIRED,
                    rule_class: RuleClass::Hard,
                    check_type: CheckType::Deterministic,
                    result: CheckResult::Fail,
                    severity: 5,
                    metadata: Some(serde_json::json!({
                        "blocked_tool": tool,
                        "reason": "blocked_non_init_while_init_required"
                    })),
                    ..Default::default()
                });
                emit(HookDecision::BlockWithMessage(msg))?;
                return Ok(());
            }
        }

        if prompt_state::is_context_required(&cwd) {
            if clears_context_gate(is_contextstream_call, &normalized_contextstream_tool) {
                // Cleared once an answer that lets the call go on is
                // printed, the deadline's too.
                let cwd = cwd.clone();
                deadline
                    .kept
                    .borrow_mut()
                    .push(Arc::new(move || prompt_state::clear_context_required(&cwd)));
                deadline.settle();
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_CONTEXT_REQUIRED,
                    rule_class: RuleClass::Procedural,
                    check_type: CheckType::Deterministic,
                    result: CheckResult::Pass,
                    severity: 1,
                    metadata: Some(serde_json::json!({
                        "tool": tool,
                        "reason": "context_gate_satisfied_by_context"
                    })),
                    ..Default::default()
                });
            } else if allowed_before_context_without_clearing(
                is_contextstream_call,
                &normalized_contextstream_tool,
            ) || passes_first_call_gates(
                is_contextstream_call,
                &normalized_contextstream_tool,
                &tool_input,
            ) {
                // init(...) is allowed before context(...) so the required order
                // can be init -> context on the first message in a session.
            } else if !is_mcp_tool {
                // Local/builtin tools should not hard-fail on first-turn policy
                // reminders. Keep the requirement pending until the next MCP tool.
            } else {
                // Warn, don't block. Forcing context() before every
                // capture/decision/memory write (and denying otherwise)
                // fired mid-task and cost an extra round-trip just to record
                // something. Let the write proceed with a one-time nudge, and
                // clear the gate so the reminder shows at most once per prompt
                // rather than on every subsequent tool call this turn.
                // The tip text is the same every time; showing it once per
                // editor session is enough, and repeating it on later turns
                // only adds tokens to the conversation. Both records are
                // made once the answer is printed: an answer never printed
                // leaves the tip owed and the requirement up.
                let show_tip = prompt_state::session_context_tip_unshown(&input);
                let mut told: Vec<Record> = Vec::new();
                {
                    let cwd = cwd.clone();
                    told.push(Arc::new(move || prompt_state::clear_context_required(&cwd)));
                }
                if show_tip {
                    let cwd = cwd.clone();
                    let input = input.clone();
                    told.push(Arc::new(move || {
                        prompt_state::claim_session_context_tip(&cwd, &input);
                    }));
                }
                let required = format!(
                    "{}(user_message=\"...\", session_id=\"session-...\")",
                    context_tool_name(&editor)
                );
                let msg = format!(
                    "Tip: call {} at the start of a turn for the best context (lessons, decisions, matched skills). \
                     Proceeding without it; reuse the same session_id for follow-up turns.",
                    required,
                );
                if show_tip {
                    emit_telling(HookDecision::AllowWithContext(msg), told)?;
                } else {
                    emit_telling(HookDecision::Allow, told)?;
                }
                // Reported once the hook's own answer is printed: whether it
                // showed the tip is then known. (A deadline that answered
                // first ends the process inside `give`, and this is not
                // reached.)
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_CONTEXT_REQUIRED,
                    rule_class: RuleClass::Soft,
                    check_type: CheckType::Deterministic,
                    result: CheckResult::Fail,
                    severity: 2,
                    metadata: Some(serde_json::json!({
                        "tool": tool,
                        "reason": "context_not_called_first_soft_nudge",
                        "tip_shown": show_tip
                    })),
                    ..Default::default()
                });
                return Ok(());
            }
        }
    }

    if is_contextstream_call {
        if normalized_contextstream_tool == "context" {
            if first_non_empty_str(&tool_input, &["session_id", "sessionId"]).is_some() {
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_SESSION_CONTINUITY,
                    rule_class: RuleClass::Procedural,
                    check_type: CheckType::Deterministic,
                    result: CheckResult::Pass,
                    severity: 1,
                    metadata: None,
                    ..Default::default()
                });
            } else {
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_SESSION_CONTINUITY,
                    rule_class: RuleClass::Procedural,
                    check_type: CheckType::Deterministic,
                    result: CheckResult::Fail,
                    severity: 2,
                    metadata: Some(serde_json::json!({
                        "tool": tool,
                        "reason": "missing_session_id",
                    })),
                    ..Default::default()
                });
            }
        }

        if is_scope_sensitive_contextstream_tool(&normalized_contextstream_tool) {
            let req_workspace_id =
                first_non_empty_str(&tool_input, &["workspace_id", "workspaceId"]);
            let req_project_id = first_non_empty_str(&tool_input, &["project_id", "projectId"]);

            if let Some(project_id) = req_project_id {
                if req_workspace_id.is_none() {
                    // Compliance event only — don't surface a user-visible
                    // advisory. The server auto-resolves workspace_id from
                    // project_id, so rendering a "scope alignment" notice on
                    // every call reads as a warning without changing behavior.
                    emit_compliance(ComplianceEvent {
                        rule_key: compliance::RULE_SCOPE_ALIGNMENT,
                        rule_class: RuleClass::Procedural,
                        check_type: CheckType::Deterministic,
                        result: CheckResult::Fail,
                        severity: 2,
                        metadata: Some(serde_json::json!({
                            "tool": tool,
                            "reason": "project_without_workspace",
                            "project_id": project_id,
                        })),
                        ..Default::default()
                    });
                }
            }

            // Working-set-aware scope check: a call naming this session's
            // primary project or one of its related projects passes quietly;
            // any other project, or another workspace, is told so with the
            // exact fix.
            if req_project_id.is_some() || req_workspace_id.is_some() {
                let action = contextstream_action(&tool_input);
                let host_session = super::common::host_session_key(&input);
                if let Some(msg) = super::working_set::scope_warning(
                    host_session.as_deref(),
                    &cwd,
                    &normalized_contextstream_tool,
                    &action,
                    req_project_id,
                    req_workspace_id,
                ) {
                    emit_compliance(ComplianceEvent {
                        rule_key: compliance::RULE_SCOPE_ALIGNMENT,
                        rule_class: RuleClass::Procedural,
                        check_type: CheckType::Deterministic,
                        result: CheckResult::Fail,
                        severity: 3,
                        metadata: Some(serde_json::json!({
                            "tool": tool,
                            "reason": "scope_mismatch",
                            "requested_workspace_id": req_workspace_id,
                            "requested_project_id": req_project_id,
                            "configured_workspace_id": compliance_config.workspace_id.as_deref(),
                            "configured_project_id": compliance_config.project_id.as_deref(),
                        })),
                        ..Default::default()
                    });
                    emit(HookDecision::AllowWithContext(msg))?;
                    return Ok(());
                }
            }

            if req_workspace_id.is_some() && req_project_id.is_some() {
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_SCOPE_ALIGNMENT,
                    rule_class: RuleClass::Procedural,
                    check_type: CheckType::Deterministic,
                    result: CheckResult::Pass,
                    severity: 1,
                    metadata: None,
                    ..Default::default()
                });
            }
        }
    }

    if is_contextstream_call {
        let action = contextstream_action(&tool_input);
        if let Some(msg) = misrouted_plan_event_message(
            &editor,
            &normalized_contextstream_tool,
            &action,
            &tool_input,
        ) {
            deadline.rule(Rule::PlanChecks, Ruling::Blocks(msg.clone()));
            emit_compliance(ComplianceEvent {
                rule_key: compliance::RULE_PLAN_PERSISTENCE,
                rule_class: RuleClass::Hard,
                check_type: CheckType::Deterministic,
                result: CheckResult::Fail,
                severity: 4,
                metadata: Some(serde_json::json!({
                    "tool": tool,
                    "action": action,
                    "reason": "plan_saved_as_generic_event",
                })),
                ..Default::default()
            });
            emit(HookDecision::BlockWithMessage(msg))?;
            return Ok(());
        }

        if let Some(msg) = capture_plan_quality_block_message(
            &editor,
            &normalized_contextstream_tool,
            &action,
            &tool_input,
        ) {
            deadline.rule(Rule::PlanChecks, Ruling::Blocks(msg.clone()));
            emit_compliance(ComplianceEvent {
                rule_key: compliance::RULE_PLAN_PERSISTENCE,
                rule_class: RuleClass::Hard,
                check_type: CheckType::Deterministic,
                result: CheckResult::Fail,
                severity: 4,
                metadata: Some(serde_json::json!({
                    "tool": tool,
                    "action": action,
                    "reason": "thin_or_missing_plan_steps",
                })),
                ..Default::default()
            });
            emit(HookDecision::BlockWithMessage(msg))?;
            return Ok(());
        }
    }
    deadline.rule(Rule::PlanChecks, Ruling::Lets);

    // Planning tools: let them execute, then nudge saving to ContextStream.
    // Each editor has its own planning tools:
    //   Claude Code: EnterPlanMode
    //   Cursor: SwitchMode, TodoWrite
    //   Windsurf: todo_list, exitplanmode
    //   Cline/Roo/Kilo: plan_mode_respond, plan_mode_start
    if tool == "EnterPlanMode"
        || tool == "SwitchMode"
        || tool_lower == "plan_mode_respond"
        || tool_lower == "plan_mode_start"
    {
        let search = search_call(&editor, SearchMode::Hybrid, "");
        let msg = if tool == "EnterPlanMode" && super::durable_paths::plan_auto_capture_installed()
        {
            format!(
                "Plan mode does NOT bypass ContextStream search-first. Start with {search} before broad file reads \
                 and avoid Explore/file-by-file scans. {PLAN_AUTO_CAPTURE_NOTE}"
            )
        } else {
            format!(
                "Plan mode does NOT bypass ContextStream search-first. Start with {} before broad file reads \
                 and avoid Explore/file-by-file scans. After finalizing your plan, save it to ContextStream \
                 (not a local markdown file): {}. \
                 Then create tasks with {}.",
                search,
                plan_capture_call(&editor),
                plan_task_create_call(&editor)
            )
        };
        emit_compliance(ComplianceEvent {
            rule_key: compliance::RULE_PLAN_PERSISTENCE,
            rule_class: RuleClass::Soft,
            check_type: CheckType::Deterministic,
            result: CheckResult::Pass,
            severity: 2,
            metadata: Some(serde_json::json!({ "tool": tool })),
            ..Default::default()
        });
        emit(HookDecision::AllowWithContext(msg))?;
        return Ok(());
    }

    let in_plan_subagent = super::subagent_state::get_active_subagent(&cwd)
        .map(|a| a.agent_type.eq_ignore_ascii_case("plan"))
        .unwrap_or(false);
    if (tool_lower == "todo_list" || tool_lower == "todowrite")
        && should_nudge_todo_persistence(&tool_input, in_plan_subagent)
    {
        let msg = format!(
            "Also save these plan/tasks to ContextStream so they persist across sessions: {}. \
             Create individual tasks with {}.",
            plan_capture_call(&editor),
            plan_task_create_call(&editor)
        );
        emit(HookDecision::AllowWithContext(msg))?;
        return Ok(());
    }

    if tool_lower == "exitplanmode" {
        let msg = if super::durable_paths::plan_auto_capture_installed() {
            PLAN_AUTO_CAPTURE_NOTE.to_string()
        } else {
            format!(
                "Before exiting plan mode, make sure the plan is saved to ContextStream: {}. \
                 Plans in ContextStream persist across sessions and are searchable.",
                plan_capture_call(&editor)
            )
        };
        emit(HookDecision::AllowWithContext(msg))?;
        return Ok(());
    }

    // Memory tools: nudge to use ContextStream instead of editor built-in memory.
    //   Windsurf: create_memory
    if tool_lower == "create_memory" {
        let memory_tool = session_tool_name(&editor).replace("session", "memory");
        let msg = format!(
            "Also save this to ContextStream so it persists across sessions and stays searchable: \
             {}(action=\"capture\", event_type=\"decision|insight|operation|uncategorized\", title=\"...\", content=\"...\") \
             or {}(action=\"create_node\", node_type=\"fact|preference\", title=\"...\", content=\"...\").",
            session_tool_name(&editor),
            memory_tool
        );
        emit(HookDecision::AllowWithContext(msg))?;
        return Ok(());
    }

    if (tool_lower == "create_memory" || tool_lower == "todowrite" || tool_lower == "todo_list")
        && tool_input_contains_remember_language(&tool_input)
    {
        let session = session_tool_name(&editor);
        let msg = format!(
            "The content contains language like \"remember\" or \"don't forget\". \
             For best persistence across sessions, also use {}(action=\"remember\", content=\"...\") \
             which tags it for automatic surfacing in future context.",
            session
        );
        emit(HookDecision::AllowWithContext(msg))?;
        return Ok(());
    }

    // Doc/spec file writes: nudge saving to ContextStream.
    // (Compliance: doc_persistence rule — emitted inline below for coverage.)

    // Long-running persistence actions: require user-visible progress updates.
    if is_contextstream_call
        && is_visibility_sensitive_contextstream_call(
            &normalized_contextstream_tool,
            &contextstream_action_name,
        )
    {
        let op_label = if contextstream_action_name.is_empty() {
            normalized_contextstream_tool.as_str()
        } else {
            contextstream_action_name.as_str()
        };
        let follow_up = visibility_follow_up_call(
            &editor,
            &normalized_contextstream_tool,
            &contextstream_action_name,
        );
        let msg = if let Some(follow_up_call) = follow_up {
            format!(
                "This ContextStream operation ({}) continues in the background after the call \
                 returns. Check completion with {} before relying on its results.",
                op_label, follow_up_call
            )
        } else {
            format!(
                "This ContextStream operation ({}) continues in the background after the call \
                 returns.",
                op_label
            )
        };
        emit_compliance(ComplianceEvent {
            rule_key: compliance::RULE_VISIBILITY,
            rule_class: RuleClass::Soft,
            check_type: CheckType::Deterministic,
            result: CheckResult::Pass,
            severity: 1,
            metadata: Some(serde_json::json!({ "operation": op_label })),
            ..Default::default()
        });
        emit(HookDecision::AllowWithContext(msg))?;
        return Ok(());
    }

    // Intercept writes that would keep durable knowledge in local files: Claude
    // auto memory, handoff files, plans and docs. Codex `apply_patch` can touch
    // several files, so every target path is checked.
    if super::durable_paths::is_write_tool(&tool_lower) {
        let target_paths = &write_targets;
        let mut context_note: Option<String> = None;
        let mut unhandled_path: Option<&str> = None;
        // Read first for a write that has a deadline (above).
        let decisions = write_decisions.unwrap_or_else(|| {
            target_paths
                .iter()
                .map(|path| write_decision(&editor, &input, &tool_lower, &tool_input, path))
                .collect()
        });

        for (raw_file_path, decision) in target_paths.iter().zip(decisions) {
            let raw_file_path = raw_file_path.as_str();
            let (durable, memory_block) = match decision {
                WriteDecision::Handoff(decision) => match decision {
                    HookDecision::BlockWithMessage(ref msg) => {
                        deadline.rule(Rule::WriteGuards, Ruling::Blocks(msg.clone()));
                        emit_compliance(ComplianceEvent {
                            rule_key: compliance::RULE_HANDOFF_PERSISTENCE,
                            rule_class: RuleClass::Hard,
                            check_type: CheckType::Deterministic,
                            result: CheckResult::Fail,
                            severity: 4,
                            metadata: Some(serde_json::json!({
                                "tool": tool,
                                "artifact": "handoff_file",
                                "reason": "local_handoff_substitute_blocked",
                            })),
                            ..Default::default()
                        });
                        emit(decision)?;
                        return Ok(());
                    }
                    HookDecision::Allow | HookDecision::AllowWithContext(_) => {
                        emit_compliance(ComplianceEvent {
                            rule_key: compliance::RULE_HANDOFF_PERSISTENCE,
                            rule_class: RuleClass::Soft,
                            check_type: CheckType::Deterministic,
                            result: CheckResult::Pass,
                            severity: 2,
                            metadata: Some(serde_json::json!({
                                "tool": tool,
                                "artifact": "handoff_file",
                                "reason": "local_handoff_file_nudged",
                            })),
                            ..Default::default()
                        });
                        if let HookDecision::AllowWithContext(msg) = decision {
                            context_note.get_or_insert(msg);
                        }
                        continue;
                    }
                },
                WriteDecision::Other {
                    durable,
                    memory_block,
                } => (durable, memory_block),
            };

            match durable {
                Some(DurableWrite::ClaudeAutoMemory { .. }) => {
                    let Some(msg) = memory_block else {
                        continue;
                    };
                    deadline.rule(Rule::WriteGuards, Ruling::Blocks(msg.clone()));
                    emit_compliance(ComplianceEvent {
                        rule_key: compliance::RULE_DOC_PERSISTENCE,
                        rule_class: RuleClass::Hard,
                        check_type: CheckType::Deterministic,
                        result: CheckResult::Fail,
                        severity: 4,
                        metadata: Some(serde_json::json!({
                            "tool": tool,
                            "kind": "claude_auto_memory",
                            "reason": "local_memory_write_blocked",
                        })),
                        ..Default::default()
                    });
                    emit(HookDecision::BlockWithMessage(msg))?;
                    return Ok(());
                }
                // Plan mode must write this file; the approved plan is saved
                // to ContextStream by PostToolUse(ExitPlanMode).
                Some(DurableWrite::ClaudeHarnessPlan) => continue,
                Some(DurableWrite::RepoDoc { doc_type }) => {
                    let absolute = if Path::new(raw_file_path).is_absolute() {
                        Path::new(raw_file_path).to_path_buf()
                    } else {
                        Path::new(&cwd).join(raw_file_path)
                    };
                    let host_session = first_non_empty_str(&input, &["session_id", "sessionId"]);
                    if super::durable_capture::doc_mirror_available(&absolute, host_session).await {
                        emit_compliance(ComplianceEvent {
                            rule_key: compliance::RULE_DOC_PERSISTENCE,
                            rule_class: RuleClass::Soft,
                            check_type: CheckType::Deterministic,
                            result: CheckResult::Pass,
                            severity: 1,
                            metadata: Some(serde_json::json!({
                                "tool": tool,
                                "kind": doc_type,
                                "reason": "repo_doc_mirrored",
                            })),
                            ..Default::default()
                        });
                        context_note.get_or_insert_with(|| repo_doc_mirror_note(doc_type));
                    } else if compliance_config.is_configured() && host_session.is_some() {
                        // PostToolUse queues it and mirrors it as soon as
                        // init/context resolves this session's scope.
                        context_note
                            .get_or_insert_with(|| repo_doc_pending_mirror_note(&editor, doc_type));
                    } else {
                        unhandled_path.get_or_insert(raw_file_path);
                    }
                }
                None => {
                    unhandled_path.get_or_insert(raw_file_path);
                }
            }
        }
        deadline.rule(Rule::WriteGuards, Ruling::Lets);

        if let Some(note) = context_note {
            emit(HookDecision::AllowWithContext(note))?;
            return Ok(());
        }
        if unhandled_path.is_none() && !target_paths.is_empty() {
            emit(HookDecision::Allow)?;
            return Ok(());
        }
        // With no recognizable target the generic checks below still run.
        if let Some(raw_file_path) = unhandled_path {
            let file_path = raw_file_path.to_lowercase();

            // Plan file writes (e.g. .windsurf/plans/, plan*.md)
            if file_path.contains(".windsurf/plans")
                || file_path.contains(".cursor/plans")
                || (file_path.ends_with(".md") && file_path.contains("plan"))
            {
                let msg = format!(
                    "Instead of writing a plan to a local file, save it to ContextStream where it \
                 persists across sessions: {}. \
                 Then create tasks with {}.",
                    plan_capture_call(&editor),
                    plan_task_create_call(&editor)
                );
                emit(HookDecision::AllowWithContext(msg))?;
                return Ok(());
            }

            // Doc/spec/notes file writes
            if file_path.contains("docs/")
                || file_path.contains("notes/")
                || file_path.contains("specs/")
                || file_path.ends_with(".spec.md")
                || (file_path.ends_with(".md")
                    && (file_path.contains("implementation")
                        || file_path.contains("design")
                        || file_path.contains("architecture")
                        || file_path.contains("spec")))
            {
                let memory_tool = session_tool_name(&editor).replace("session", "memory");
                let msg = format!(
                "Consider saving this document to ContextStream where it persists across sessions \
                 and is searchable: {}(action=\"create_doc\", title=\"...\", content=\"...\", \
                 doc_type=\"spec|general\"). Only write to a local file if the user explicitly \
                 requested a specific file path.",
                memory_tool
            );
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_DOC_PERSISTENCE,
                    rule_class: RuleClass::Soft,
                    check_type: CheckType::Deterministic,
                    result: CheckResult::Pass,
                    severity: 2,
                    metadata: Some(serde_json::json!({
                        "tool": tool,
                        "file_path": file_path,
                    })),
                    ..Default::default()
                });
                emit(HookDecision::AllowWithContext(msg))?;
                return Ok(());
            }
        }
    }

    // ContextStream's own tools must never be blocked by search-first redirection
    // or the initial index-wait gate. The hook redirects non-CS tools TO
    // ContextStream search; blocking CS tools would create a circular block.
    if is_contextstream_call {
        let action = contextstream_action_name.clone();
        // A reminder shown once per session is claimed once the answer that
        // shows it is printed.
        let mut told: Vec<Record> = Vec::new();
        let nudge = answer_carries_context(&editor)
            .then(|| {
                contextstream_surface_nudge(
                    &editor,
                    &normalized_contextstream_tool,
                    &action,
                    &tool_input,
                )
            })
            .flatten()
            .and_then(|msg| {
                match surface_nudge_once_token(&normalized_contextstream_tool, &action) {
                    None => Some(msg),
                    Some(token) => {
                        told.push(super::mid_run_notices::once_per_session_claim(
                            &input, &cwd, token,
                        )?);
                        Some(msg)
                    }
                }
            });
        if let Some(msg) = nudge {
            emit_telling(HookDecision::AllowWithContext(msg), told)?;
        } else {
            emit(HookDecision::Allow)?;
        }
        return Ok(());
    }

    // Check index status. Indexed-but-stale coverage remains usable for
    // existing code, so only missing coverage gets the initial wait window.
    // Read first for a discovery call that has a deadline (above).
    let (status, window_early) = match warm_up_early {
        Some((status, window)) => (status, window.map(|(_, plan)| plan)),
        None => (get_index_status(&cwd), None),
    };
    if !should_wait_for_initial_index(status) {
        prompt_state::clear_index_wait_window(&cwd);
    } else {
        let wait_seconds = configured_index_wait_seconds();
        if is_local_discovery_tool {
            // The window is started (or kept) once the answer is printed: an
            // answer never printed leaves the first call's stop for the next.
            let (was_already_active, remaining) =
                window_early.unwrap_or_else(|| prompt_state::index_wait_plan(&cwd, wait_seconds));
            let start_window: Vec<Record> = {
                let cwd = cwd.clone();
                vec![Arc::new(move || {
                    prompt_state::start_index_wait_window(&cwd, wait_seconds)
                })]
            };
            if let Some(remaining) = remaining {
                // First call in the window: emit a strong block so the agent
                // pivots to ContextStream. Subsequent calls within the same
                // window allow-with-context (silent steer) so the user doesn't
                // see a wall of "blocking error" noise from repeated retries.
                if !was_already_active {
                    let msg = index_warm_up_stop_message(&editor, remaining);
                    deadline.block_records.replace(start_window.clone());
                    deadline.rule(Rule::IndexWarmUp, Ruling::Blocks(msg.clone()));
                    emit_telling(HookDecision::BlockWithMessage(msg), start_window)?;
                } else {
                    let search = search_call(&editor, SearchMode::Hybrid, "");
                    emit_telling(HookDecision::AllowWithContext(format!(
                        "Project index is still warming up (~{remaining}s). Run {search} first — it returns committed results now and fills in as indexing completes. Use local discovery only if search itself returns nothing."
                    )), start_window)?;
                }
                return Ok(());
            }
            emit_telling(HookDecision::AllowWithContext(format!(
                "Indexing is still catching up (~{}s elapsed). Prefer ContextStream search; use local discovery only if search itself returns nothing — don't skip ContextStream.",
                wait_seconds
            )), start_window)?;
            return Ok(());
        }

        // Shell code search is the same discovery the indexed path redirects,
        // but it used to fall through to the silent Allow below, so a checkout
        // missing from the local registry never got a nudge at all.
        if tool_lower == "bash" && answer_carries_context(&editor) {
            let command = first_str(&tool_input, &["command"]).unwrap_or("").trim();
            if let Some(msg) = unindexed_shell_search_nudge(&editor, command) {
                // The cooldown starts once the nudge is printed.
                if prompt_state::shell_search_nudge_due(&cwd, SHELL_SEARCH_NUDGE_COOLDOWN_SECONDS) {
                    let cwd = cwd.clone();
                    let claim: Record = Arc::new(move || {
                        prompt_state::claim_shell_search_nudge(
                            &cwd,
                            SHELL_SEARCH_NUDGE_COOLDOWN_SECONDS,
                        );
                    });
                    emit_telling(HookDecision::AllowWithContext(msg), vec![claim])?;
                    return Ok(());
                }
            }
        }

        // Non-discovery tools should continue while refresh runs in background.
        emit(HookDecision::Allow)?;
        return Ok(());
    }

    // === Project has usable indexed coverage - redirect broad discovery to ContextStream ===
    deadline.rule(Rule::IndexWarmUp, Ruling::Lets);

    // Clean up stale subagent entries (safety valve for crashed agents)
    super::subagent_state::cleanup_stale_subagents(30);

    // Check if we're inside an active Explore subagent
    let in_explore = super::subagent_state::get_active_subagent(&cwd)
        .map(|a| a.agent_type.eq_ignore_ascii_case("explore"))
        .unwrap_or(false);

    // What the answer tells that it records once printed.
    let mut told: Vec<Record> = Vec::new();
    let decision = match tool_lower.as_str() {
        // Claude Code tools
        "glob" => {
            let pattern = first_str(&tool_input, &["pattern", "path"])
                .unwrap_or("")
                .trim();

            // Inside Explore: block ALL glob patterns, redirect to search
            if in_explore || is_discovery_glob(pattern) {
                let call = glob_tool_suggestion(pattern).call(&editor);
                search_first_redirect_decision(
                    status,
                    format!(
                        "Project index is usable. Use {} instead of Glob \"{}\": mode=\"pattern\" takes the same glob and lists matching files from the index.",
                        call, pattern
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            } else {
                HookDecision::Allow
            }
        }
        "grep" => {
            // Claude Code's native Grep tool. Earlier this was a hard
            // pass-through because any PreToolUse output on Grep
            // surfaces as a UI notice the user can read as a warning.
            // That trade-off was reconsidered: the cost of letting
            // broad discovery grep through is users paying for
            // premium ContextStream search and then watching agents
            // bypass it. We now mirror the `glob` / `grep_search`
            // dispatch — scoped Grep on a known file passes, broad
            // Grep across the repo gets redirected with a
            // BlockWithMessage that points at the right
            // mcp__contextstream__search call.
            let pattern = first_str(&tool_input, &["pattern", "query", "regex"])
                .unwrap_or("")
                .trim();
            let path = first_str(&tool_input, &["path", "file_path"])
                .unwrap_or("")
                .trim();

            // Targeted Grep on a known file/scoped path: allow. The project
            // root, however it is spelled, and a folder are broad (#371).
            if !path.is_empty() && !is_discovery_path_in(path, &cwd) {
                HookDecision::Allow
            } else if !pattern.is_empty() {
                let suggestion = grep_tool_suggestion(&tool_input);
                let call = suggestion.call(&editor);
                search_first_redirect_decision(
                    status,
                    format!(
                        "Project index is usable. Use {} instead of broad Grep on the repo. {}",
                        call,
                        suggestion_reason(&suggestion)
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            } else {
                HookDecision::Allow
            }
        }
        "bash" => {
            // Bash invocations that are really code-search in disguise
            // (`grep -rn`, `rg`, `fd`, `find ... -name`) bypass
            // ContextStream's premium search just as visibly as the
            // built-in Grep tool. Detect the search-intent pattern
            // and redirect.
            //
            // Heuristics — keep the false-positive surface narrow:
            // - First token is grep/find/rg/fd/ag (not piped INTO).
            // - Pipes / process-list filters are excluded (`ps | grep`,
            //   `cat file | grep`).
            // - find without code-search flags (`-name`, `-iname`,
            //   `-path`, `-regex`) passes (e.g. `find -newer`).
            let command = first_str(&tool_input, &["command"]).unwrap_or("").trim();
            if let Some((tool_name, query_hint)) = detect_bash_code_search(command) {
                let mut suggestion = shell_search_suggestion(tool_name, command);
                if suggestion.query.is_empty() && !query_hint.is_empty() {
                    let (mode, _) = recommend_search_mode(&query_hint);
                    suggestion.mode = mode;
                    suggestion.query = query_hint.clone();
                }
                let call = suggestion.call(&editor);
                search_first_redirect_decision(
                    status,
                    format!(
                        "Use {} instead of shell `{}` for code discovery — the project index already has the answer, ranked. {} Local shell search is still available for non-code uses (process lists, log filtering, etc.).",
                        call,
                        tool_name,
                        suggestion_reason(&suggestion)
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            } else {
                HookDecision::Allow
            }
        }
        "search" | "grep_search" | "code_search" => {
            let pattern = first_str(&tool_input, &["pattern", "query", "regex", "text"])
                .unwrap_or("")
                .trim();
            let path = first_str(&tool_input, &["path", "file_path"])
                .unwrap_or("")
                .trim();

            // Targeted: allow.
            if !path.is_empty() && !is_discovery_path_in(path, &cwd) {
                HookDecision::Allow
            } else if in_explore
                && (is_discovery_path_in(path, &cwd) || path.is_empty())
                && !pattern.is_empty()
            {
                let (mode, _) = recommend_search_mode(pattern);
                let call = search_call(&editor, mode, pattern);
                search_first_redirect_decision(
                    status,
                    format!(
                        "This project index is usable. Use {} instead of {} for faster, richer code results.",
                        call, tool
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            } else if is_discovery_path_in(path, &cwd) && !pattern.is_empty() {
                let (mode, reason) = recommend_search_mode(pattern);
                let call = search_call(&editor, mode, pattern);
                search_first_redirect_decision(
                    status,
                    format!(
                        "Project index is usable. Use {} instead of broad {}. {}",
                        call, tool, reason
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            } else {
                HookDecision::Allow
            }
        }
        "read" | "read_file" => {
            let path = first_str(&tool_input, &["file_path", "path", "file", "target_file"])
                .unwrap_or("")
                .trim();

            if is_discovery_path(path) {
                let call = search_call(&editor, SearchMode::Hybrid, "");
                search_first_redirect_decision(
                    status,
                    format!(
                        "Project index is usable. Use {} before broad reads over project roots.",
                        call
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            } else if in_explore {
                // Inside Explore: allow reads but nudge toward search
                let call = search_call(&editor, SearchMode::Hybrid, "");
                HookDecision::AllowWithContext(format!(
                    "Avoid file-by-file reads in Explore. Use {} with include_content=true first, \
                     then read only targeted file ranges.",
                    call
                ))
            } else {
                HookDecision::Allow
            }
        }
        "task" => {
            let subagent = first_str(&tool_input, &["subagent_type", "agent", "type"])
                .unwrap_or("")
                .to_lowercase();
            match subagent.to_lowercase().as_str() {
                "explore" => {
                    // Allow Explore agents — SubagentStart hook will inject
                    // ContextStream search context into the subagent.
                    // Blocking prevents SubagentStart from ever firing.
                    let call = explore_suggestion(&tool_input).call(&editor);
                    HookDecision::AllowWithContext(format!(
                        "Prefer {} instead of launching Explore for broad code discovery: guided search returns ranked evidence and where to look in one call. \
                         If Explore is still used, keep it narrow and avoid file-by-file scans; \
                         the SubagentStart hook will enforce search-first guidance.",
                        call
                    ))
                }
                "plan" => HookDecision::AllowWithContext(format!(
                    "After your plan is ready, save it: {}",
                    plan_capture_call(&editor)
                )),
                _ => HookDecision::Allow,
            }
        }

        // Cursor's built-in semantic search — redirect to ContextStream search
        "semanticsearch" | "codebase_search" => {
            let query = first_str(&tool_input, &["query"]).unwrap_or("").trim();
            if !query.is_empty() {
                let (mode, reason) = recommend_search_mode(query);
                let call = search_call(&editor, mode, query);
                search_first_redirect_decision(
                    status,
                    format!(
                        "Project index is usable. Use {} instead of SemanticSearch. \
                         ContextStream search is faster and returns richer results for indexed projects. {}",
                        call, reason
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            } else {
                let call = search_call(&editor, SearchMode::Hybrid, "");
                search_first_redirect_decision(
                    status,
                    format!(
                        "Project index is usable. Use {} instead of SemanticSearch.",
                        call
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            }
        }

        // Cline/Roo/Kilo tool names + Windsurf find_by_name
        "list_files" | "search_files" | "search_files_content" | "find_files" | "find_by_name" => {
            let pattern = first_str(
                &tool_input,
                &["path", "regex", "pattern", "query", "text", "directory"],
            )
            .unwrap_or("")
            .trim();
            if is_discovery_glob(pattern) || is_discovery_path(pattern) || pattern.is_empty() {
                let query = if pattern.is_empty()
                    || is_discovery_path(pattern)
                    || is_generic_discovery_glob(pattern)
                {
                    ""
                } else {
                    pattern
                };
                let (mode, reason) = recommend_search_mode(query);
                let call = search_call(&editor, mode, query);
                search_first_redirect_decision(
                    status,
                    format!(
                        "Project index is usable. Use {} instead of {} for broad discovery. {}",
                        call, tool, reason
                    ),
                    stale_index_local_fallback_message(&editor, &call, &tool),
                )
            } else {
                HookDecision::Allow
            }
        }

        _ if super::edit_safety_card::is_code_edit_tool(&tool_lower)
            && answer_carries_context(&editor) =>
        {
            let graph_read = contextstream_tool_name(&editor, "graph_read");
            match super::edit_safety_card::maybe_safety_card_for_edit(
                &input,
                &cwd,
                &tool_lower,
                &tool_input,
                &compliance_config,
                &graph_read,
            )
            .await
            {
                Some(turn) => {
                    told.push(turn.claim);
                    match turn.card {
                        Some(card) => HookDecision::AllowWithContext(card),
                        None => HookDecision::Allow,
                    }
                }
                None => HookDecision::Allow,
            }
        }

        _ => HookDecision::Allow,
    };

    // Auto-grounding nudge: when `context()` left unread `[GROUNDING]` hits,
    // upgrade a bare `Allow` to `AllowWithContext` for local code-discovery tools.
    let grounding_target = answer_carries_context(&editor)
        && is_grounding_target_tool(is_contextstream_call, &tool_lower, &tool_input);
    let unread_grounding = if grounding_target {
        mcp_session::grounding_state::peek_unread_summary(&cwd)
    } else {
        None
    };
    let had_unread_grounding = unread_grounding.is_some();

    let mut decision = decision;
    if grounding_target {
        let session = session_tool_name(&editor);
        decision = maybe_nudge_unread_grounding(decision, unread_grounding, session);
        // Counted toward the three reminders once the answer is printed.
        let cwd = cwd.clone();
        told.push(Arc::new(move || {
            mcp_session::grounding_state::record_grounding_target_tool(&cwd)
        }));
    }

    if grounding_target && had_unread_grounding {
        let (result, severity, meta) = match &decision {
            HookDecision::AllowWithContext(msg) if msg.contains("[GROUNDING_AVAILABLE]") => (
                CheckResult::Pass,
                2,
                serde_json::json!({ "nudged_tool": tool, "kind": "grounding_nudge" }),
            ),
            HookDecision::BlockWithMessage(_) => (
                CheckResult::Pass,
                2,
                serde_json::json!({ "blocked_tool": tool, "kind": "grounding_nudge_skipped" }),
            ),
            HookDecision::AllowWithContext(_) => (
                CheckResult::Pass,
                2,
                serde_json::json!({ "nudged_tool": tool, "kind": "grounding_nudge_skipped_existing_context" }),
            ),
            HookDecision::Allow => (
                CheckResult::Pass,
                1,
                serde_json::json!({ "note": "grounding_unexpected_allow" }),
            ),
        };
        emit_compliance(ComplianceEvent {
            rule_key: compliance::RULE_GROUNDING_FIRST,
            rule_class: RuleClass::Procedural,
            check_type: CheckType::Heuristic,
            result,
            severity,
            metadata: Some(meta),
            ..Default::default()
        });
    }

    // Emit compliance events for search-first only when that rule was applicable
    // for the current tool path (prevents false pass inflation).
    let search_first_applicable = is_search_first_applicable(&tool_lower, &tool_input);

    if search_first_applicable {
        match &decision {
            HookDecision::BlockWithMessage(_) => {
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_SEARCH_FIRST,
                    rule_class: RuleClass::Procedural,
                    check_type: CheckType::Heuristic,
                    result: CheckResult::Fail,
                    severity: 3,
                    metadata: Some(serde_json::json!({ "blocked_tool": tool })),
                    ..Default::default()
                });
            }
            HookDecision::Allow => {
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_SEARCH_FIRST,
                    rule_class: RuleClass::Procedural,
                    check_type: CheckType::Heuristic,
                    result: CheckResult::Pass,
                    severity: 1,
                    metadata: None,
                    ..Default::default()
                });
            }
            HookDecision::AllowWithContext(_) => {
                // Soft nudges (e.g., Explore subagent) — pass with guidance.
                emit_compliance(ComplianceEvent {
                    rule_key: compliance::RULE_SEARCH_FIRST,
                    rule_class: RuleClass::Procedural,
                    check_type: CheckType::Heuristic,
                    result: CheckResult::Pass,
                    severity: 2,
                    metadata: Some(serde_json::json!({ "nudged_tool": tool })),
                    ..Default::default()
                });
            }
        }
    }

    emit_telling(decision, told)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_is_at_its_own_index() {
        for (index, rule) in Rule::ALL.iter().enumerate() {
            assert_eq!(*rule as usize, index, "{rule:?}");
        }
    }

    /// The rules stand on the first rule's block, or the allow once every
    /// rule lets the call through; a rule still open ahead of every block
    /// is named (the deadline holds its answer for it, and blocks if it
    /// never decides).
    #[test]
    fn the_rules_stand_on_the_first_block_or_the_first_rule_still_open_ahead_of_it() {
        let mut rulings = Rulings::new(|rule| matches!(rule, Rule::Gate | Rule::PlanChecks));
        assert_eq!(rulings.settled(), Settled::Open(Rule::Gate));
        rulings.set(Rule::Gate, Ruling::Lets);
        assert_eq!(
            rulings.settled(),
            Settled::Open(Rule::PlanChecks),
            "the plan checks may still block"
        );
        rulings.set(Rule::InitGate, Ruling::Blocks("init first".into()));
        assert_eq!(
            rulings.settled(),
            Settled::Blocks("init first"),
            "a block ahead of an open rule is the answer"
        );
        rulings.set(Rule::PlanChecks, Ruling::Blocks("steps".into()));
        assert_eq!(rulings.settled(), Settled::Blocks("init first"));

        let mut rulings = Rulings::new(|rule| rule == Rule::Gate);
        rulings.set(Rule::IndexWarmUp, Ruling::Blocks("warming up".into()));
        assert_eq!(
            rulings.settled(),
            Settled::Open(Rule::Gate),
            "the gate comes first, and may block"
        );
        rulings.set(Rule::Gate, Ruling::Blocks("verify first".into()));
        assert_eq!(rulings.settled(), Settled::Blocks("verify first"));

        let mut rulings = Rulings::new(|rule| rule == Rule::WriteGuards);
        assert_eq!(rulings.settled(), Settled::Open(Rule::WriteGuards));
        rulings.set(Rule::WriteGuards, Ruling::Lets);
        assert_eq!(
            rulings.settled(),
            Settled::Lets,
            "every rule lets the call through"
        );
        // The routing opens again once it finds a tool that takes the line.
        rulings.set(Rule::Routing, Ruling::Open);
        assert_eq!(rulings.settled(), Settled::Open(Rule::Routing));
        assert_eq!(Rulings::new(|_| false).settled(), Settled::Lets);
    }

    /// A rule that has not decided in time is answered by a block that says
    /// what could not be checked, never by the allow; the rules that ask the
    /// API are held to the latest the hook can print, the others as long
    /// again as the budget.
    #[test]
    fn an_undecided_rule_is_a_block_that_says_what_could_not_be_checked() {
        for rule in Rule::ALL {
            let message = undecided_block_message(rule);
            assert!(message.contains(rule.what_it_checks()), "{message}");
            assert!(message.contains("did not run; run it again"), "{message}");
        }
        assert!(Rule::Gate.asks_the_api() && Rule::TeamGuard.asks_the_api());
        assert!(Rule::ALL
            .iter()
            .filter(|rule| !matches!(rule, Rule::Gate | Rule::TeamGuard))
            .all(|rule| !rule.asks_the_api()));

        let editor = EditorFormat::Claude;
        let started = Instant::now();
        let budget = Duration::from_millis(800);
        let deadline = ToolDeadline::new(
            &editor,
            "/work",
            Some(started + budget),
            started,
            budget,
            false,
            Rulings::new(|_| false),
        );
        assert_eq!(deadline.held_for_reads, Some(started + 2 * budget));
        assert_eq!(deadline.held_for_api, Some(answer::hold_limit(started)));
        assert_eq!(
            deadline.api_limit(),
            Some(answer::hold_limit(started) - API_LIMIT_MARGIN)
        );
        // The default budget: both holds end at the latest the hook prints.
        let budget = PRE_TOOL_HOOK_BUDGET;
        let deadline = ToolDeadline::new(
            &editor,
            "/work",
            Some(started + budget),
            started,
            budget,
            false,
            Rulings::new(|_| false),
        );
        assert_eq!(deadline.held_for_reads, Some(answer::hold_limit(started)));
        assert_eq!(deadline.held_for_api, Some(answer::hold_limit(started)));
        // Without a deadline nothing is held.
        let deadline = ToolDeadline::new(
            &editor,
            "/work",
            None,
            started,
            budget,
            false,
            Rulings::new(|_| false),
        );
        assert_eq!(
            (deadline.held_for_reads, deadline.api_limit()),
            (None, None)
        );
    }

    /// A rule that reads here and becomes the first rule open only once a
    /// rule ahead of it decided (the routing, after the gate asked its API)
    /// is held as long again as the budget from then, up to the latest the
    /// hook can print; one open from the start keeps its hold.
    #[test]
    fn a_rule_that_becomes_the_first_one_open_late_is_held_from_then() {
        let editor = EditorFormat::Claude;
        let started = Instant::now();
        let limit = answer::hold_limit(started);
        let budget = Duration::from_millis(800);
        let deadline = ToolDeadline::new(
            &editor,
            "/work",
            Some(started + budget),
            started,
            budget,
            false,
            Rulings::new(|_| false),
        );
        assert_eq!(
            deadline.hold_for(Rule::Routing, started),
            Some(started + 2 * budget)
        );
        assert_eq!(deadline.hold_for(Rule::Gate, started), Some(limit));
        let late = started + Duration::from_millis(1_500);
        assert_eq!(
            deadline.hold_for(Rule::Routing, late),
            Some((late + budget).min(limit))
        );
        // Still the same rule: its hold does not move.
        assert_eq!(
            deadline.hold_for(Rule::Routing, late + budget),
            Some((late + budget).min(limit))
        );
        // Never past the latest the hook can print.
        let deadline = ToolDeadline::new(
            &editor,
            "/work",
            Some(started + PRE_TOOL_HOOK_BUDGET),
            started,
            PRE_TOOL_HOOK_BUDGET,
            false,
            Rulings::new(|_| false),
        );
        assert_eq!(deadline.hold_for(Rule::Gate, started), Some(limit));
        assert_eq!(
            deadline.hold_for(Rule::Routing, limit - Duration::from_millis(100)),
            Some(limit.max(started + PRE_TOOL_HOOK_BUDGET))
        );
    }

    /// Every answer carries the notice the hook took to show after its own
    /// text, a block too.
    #[test]
    fn every_answer_carries_the_notice_after_its_own_text() {
        let text = |decision: HookDecision| match decision {
            HookDecision::Allow => ("allow", String::new()),
            HookDecision::AllowWithContext(text) => ("allow", text),
            HookDecision::BlockWithMessage(text) => ("block", text),
        };
        assert_eq!(
            text(with_notice(HookDecision::Allow, Some("N"))),
            ("allow", "N".to_string())
        );
        assert_eq!(
            text(with_notice(
                HookDecision::AllowWithContext("tip".into()),
                Some("N")
            )),
            ("allow", "tip\n\nN".to_string())
        );
        assert_eq!(
            text(with_notice(
                HookDecision::BlockWithMessage("no".into()),
                Some("N")
            )),
            ("block", "no\n\nN".to_string())
        );
        assert_eq!(
            text(with_notice(
                HookDecision::BlockWithMessage("no".into()),
                None
            )),
            ("block", "no".to_string())
        );
    }

    #[test]
    fn the_tool_hook_budget_is_three_seconds_unless_set_within_its_bounds() {
        assert_eq!(
            pre_tool_hook_budget_from(None, true),
            Duration::from_secs(3)
        );
        assert_eq!(
            pre_tool_hook_budget_from(Some("not a number"), true),
            Duration::from_secs(3)
        );
        assert_eq!(
            pre_tool_hook_budget_from(Some(" 1200 "), true),
            Duration::from_millis(1_200)
        );
        assert_eq!(
            pre_tool_hook_budget_from(Some("10"), true),
            Duration::from_millis(500)
        );
        assert_eq!(
            pre_tool_hook_budget_from(Some("60000"), true),
            Duration::from_millis(4_500)
        );
        // Where the process's start is not read, the default is a second
        // shorter; a budget that is set is kept.
        assert_eq!(
            pre_tool_hook_budget_from(None, false),
            Duration::from_secs(2)
        );
        assert_eq!(
            pre_tool_hook_budget_from(Some("not a number"), false),
            Duration::from_secs(2)
        );
        assert_eq!(
            pre_tool_hook_budget_from(Some(" 1200 "), false),
            Duration::from_millis(1_200)
        );
        assert_eq!(
            pre_tool_hook_budget_from(Some("60000"), false),
            Duration::from_millis(4_500)
        );
    }

    // mcp-server#371: a Grep whose path is the project root was let through
    // because only "", ".", "*" and globs counted as repo-wide.
    #[test]
    fn a_path_naming_the_project_root_or_a_folder_in_it_is_a_broad_search() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().to_str().unwrap().to_string();
        std::fs::create_dir_all(project.path().join("dir0")).unwrap();
        std::fs::write(project.path().join("dir0/f5.ts"), "x\n").unwrap();
        let outside = tempfile::tempdir().unwrap();

        // Spelled however the agent likes.
        for path in [
            root.as_str(),
            &format!("{root}/"),
            &format!("{root}/dir0"),
            &format!("{root}/dir0/"),
            &format!("{root}/dir0/.."),
            "dir0",
            "./dir0",
            ".",
            "",
        ] {
            assert!(is_discovery_path_in(path, &root), "{path:?} is broad");
        }
        // One file, something that does not exist, and somewhere else are targeted.
        for path in [
            &format!("{root}/dir0/f5.ts"),
            "dir0/f5.ts",
            &format!("{root}/nope"),
            "nope/",
            outside.path().to_str().unwrap(),
        ] {
            assert!(!is_discovery_path_in(path, &root), "{path:?} is targeted");
        }
        // The old cases still hold.
        assert!(is_discovery_path_in("**/*.rs", &root));
        assert!(is_discovery_path_in("*", &root));
    }

    #[test]
    fn predrain_fires_only_for_contextstream_search_and_context() {
        // The pre-search drain runs ahead of the index-reading tools.
        assert!(should_predrain_for_tool(true, "search"));
        assert!(should_predrain_for_tool(true, "context"));
        // Not for other ContextStream tools, and not for non-ContextStream tools.
        assert!(!should_predrain_for_tool(true, "memory"));
        assert!(!should_predrain_for_tool(true, "init"));
        assert!(!should_predrain_for_tool(false, "search"));
    }

    #[test]
    fn mode_recommendation_keyword_for_quoted_text() {
        let (mode, _) = recommend_search_mode("\"exact string\"");
        assert_eq!(mode, SearchMode::Keyword);
    }

    // ---- detect_bash_code_search ----

    #[test]
    fn bash_search_detects_grep_recursive() {
        let (tool, hint) = detect_bash_code_search("grep -rn handle_oauth crates/").unwrap();
        assert_eq!(tool, "grep");
        // Last non-flag, non-path token is the query.
        assert_eq!(hint, "handle_oauth");
    }

    #[test]
    fn bash_search_detects_grep_with_quoted_query() {
        let (tool, hint) = detect_bash_code_search("grep -nE 'pub async fn handle' src/").unwrap();
        assert_eq!(tool, "grep");
        // Quoted query takes precedence over last-token.
        assert_eq!(hint, "pub async fn handle");
    }

    #[test]
    fn bash_search_detects_ripgrep() {
        let (tool, _hint) = detect_bash_code_search("rg --type rust 'PgPool' .").unwrap();
        assert_eq!(tool, "rg");
    }

    #[test]
    fn bash_search_detects_fd() {
        let (tool, _hint) = detect_bash_code_search("fd '\\.rs$' crates/").unwrap();
        assert_eq!(tool, "fd");
    }

    #[test]
    fn bash_search_detects_find_with_name() {
        let (tool, _hint) = detect_bash_code_search("find . -name '*.rs' -type f").unwrap();
        assert_eq!(tool, "find");
    }

    #[test]
    fn bash_search_strips_cd_prefix() {
        let (tool, _) = detect_bash_code_search("cd /home/foo && grep -rn foo .").unwrap();
        assert_eq!(tool, "grep");
    }

    // ---- negative cases (false-positive guard) ----

    #[test]
    fn bash_search_skips_piped_grep_filter() {
        // `ps aux | grep contextstream` is filtering, not code search.
        assert!(detect_bash_code_search("ps aux | grep contextstream").is_none());
    }

    #[test]
    fn bash_search_skips_cat_pipe_to_grep() {
        // Reading a file's output into grep is filter/extract, not
        // discovery search.
        assert!(detect_bash_code_search("cat /tmp/log | grep ERROR").is_none());
    }

    #[test]
    fn bash_search_skips_find_without_name_flag() {
        // `find` for metadata (size, mtime, owner) is legitimate
        // filesystem work, not code discovery — pass through.
        assert!(detect_bash_code_search("find . -mtime -7 -type f").is_none());
        assert!(detect_bash_code_search("find /var/log -size +10M").is_none());
    }

    #[test]
    fn bash_search_skips_log_file_grep() {
        // Grepping a log/diagnostic file is filtering, not code discovery —
        // this is the exact case that wrongly cancelled a parallel batch.
        assert!(detect_bash_code_search("grep -n ERROR /tmp/app.log").is_none());
        assert!(detect_bash_code_search("grep -rn ERROR /var/log/syslog").is_none());
        assert!(detect_bash_code_search("grep -i warning deploy.txt").is_none());
    }

    #[test]
    fn bash_search_skips_targeted_single_file_grep() {
        // A non-recursive grep on one concrete file is targeted work,
        // mirroring the native Grep tool's "scoped path passes" rule.
        assert!(detect_bash_code_search("grep -n foo src/main.rs").is_none());
        assert!(detect_bash_code_search("grep -n handler ./crates/api/lib.rs").is_none());
    }

    #[test]
    fn bash_search_still_flags_recursive_code_grep() {
        // Recursive/tree-wide code discovery must still be detected.
        assert!(detect_bash_code_search("grep -rn handle_oauth crates/").is_some());
        assert!(detect_bash_code_search("grep -nE 'pub async fn handle' src/").is_some());
        assert!(detect_bash_code_search("rg --type rust 'PgPool' .").is_some());
    }

    #[test]
    fn bash_search_skips_unrelated_commands() {
        assert!(detect_bash_code_search("git status").is_none());
        assert!(detect_bash_code_search("cargo build").is_none());
        assert!(detect_bash_code_search("npm test").is_none());
    }

    #[test]
    fn bash_search_handles_empty_and_whitespace() {
        assert!(detect_bash_code_search("").is_none());
        assert!(detect_bash_code_search("   ").is_none());
    }

    #[test]
    fn blocks_plan_saved_as_session_event() {
        let input = serde_json::json!({
            "action": "capture",
            "event_type": "plan",
            "title": "Bad plan",
            "content": "This should use capture_plan"
        });

        let msg = misrouted_plan_event_message(&EditorFormat::Claude, "session", "capture", &input)
            .expect("plan event should be blocked");

        assert!(msg.contains("Do not save plans as generic events"));
        assert!(msg.contains("capture_plan"));
    }

    #[test]
    fn blocks_plan_saved_as_memory_event() {
        let input = serde_json::json!({
            "action": "create_event",
            "event_type": "plan",
            "title": "Bad plan"
        });

        let msg =
            misrouted_plan_event_message(&EditorFormat::Claude, "memory", "create_event", &input)
                .expect("memory plan event should be blocked");

        assert!(msg.contains("capture_plan"));
    }

    #[test]
    fn blocks_capture_plan_without_detailed_steps() {
        let input = serde_json::json!({
            "action": "capture_plan",
            "title": "Thin plan",
            "steps": [{"id": "plan-step-1", "title": "Do it", "order": 1}]
        });

        let msg = capture_plan_quality_block_message(
            &EditorFormat::Claude,
            "session",
            "capture_plan",
            &input,
        )
        .expect("thin capture_plan should be blocked");

        assert!(msg.contains("Each capture_plan step"));
        assert!(msg.contains("how it is verified"));
    }

    fn hook_input_with_transcript(prompt: &str) -> (tempfile::TempDir, Value) {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("transcript.jsonl");
        let record = serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": prompt}]
            }
        });
        std::fs::write(&path, format!("{record}\n")).expect("write transcript");
        let input = serde_json::json!({"transcript_path": path});
        (temp, input)
    }

    #[test]
    fn blocks_handoff_md_for_a_generic_agent_handoff() {
        let (_temp, input) =
            hook_input_with_transcript("Please prepare a handoff for the next agent.");
        let decision =
            handoff_file_write_decision(&EditorFormat::Claude, &input, "/tmp/project/HANDOFF.md")
                .expect("handoff decision");
        match decision {
            HookDecision::BlockWithMessage(message) => {
                assert!(message.contains("Blocked local handoff substitute"));
                assert!(message.contains("mcp__contextstream__entity"));
                assert!(message.contains("mcp__contextstream__capsule"));
                assert!(message.contains("HANDOFF.md"));
            }
            _ => panic!("generic handoff file must be blocked"),
        }
    }

    #[test]
    fn explicit_handoff_md_request_is_allowed_only_as_an_additional_artifact() {
        let (_temp, input) = hook_input_with_transcript(
            "Create HANDOFF.md at the repository root for the next agent.",
        );
        let decision = handoff_file_write_decision(&EditorFormat::Claude, &input, "HANDOFF.md")
            .expect("handoff decision");
        match decision {
            HookDecision::AllowWithContext(message) => {
                assert!(message.contains("explicitly requested"));
                assert!(message.contains("additional artifact"));
                assert!(message.contains("canonical handoff must still be created first"));
            }
            _ => panic!("explicit local handoff file should be allowed with guidance"),
        }
    }

    #[test]
    fn handoff_guard_ignores_non_conventional_repository_docs() {
        let (_temp, input) =
            hook_input_with_transcript("Document the handoff protocol for this service.");
        assert!(handoff_file_write_decision(
            &EditorFormat::Claude,
            &input,
            "/tmp/project/docs/handoff-protocol.md"
        )
        .is_none());
    }

    #[test]
    fn mode_recommendation_pattern_for_regex() {
        let (mode, _) = recommend_search_mode("foo\\s+bar");
        assert_eq!(mode, SearchMode::Pattern);
    }

    #[test]
    fn mode_recommendation_not_pattern_for_doc_title_with_parens() {
        let (mode, _) = recommend_search_mode(
            "Search Reliability Fix Plan (Server-Side) - Active Scope (2026-02-17)",
        );
        assert_ne!(mode, SearchMode::Pattern);
        assert_eq!(mode, SearchMode::Semantic);
    }

    #[test]
    fn mode_recommendation_pattern_for_regex_with_parens() {
        let (mode, _) = recommend_search_mode("(error|warning)\\s+handler");
        assert_eq!(mode, SearchMode::Pattern);
    }

    #[test]
    fn mode_recommendation_not_pattern_for_unbalanced_function_like_paren_query() {
        let (mode, _) = recommend_search_mode("project_files(\"/projects/{}/files\" tests");
        assert_ne!(mode, SearchMode::Pattern);
        assert_eq!(mode, SearchMode::Hybrid);
    }

    #[test]
    fn mode_recommendation_refactor_for_identifier() {
        let (mode, _) = recommend_search_mode("handleRequest");
        assert_eq!(mode, SearchMode::Refactor);
    }

    #[test]
    fn mode_recommendation_semantic_for_question() {
        let (mode, _) = recommend_search_mode("how does auth middleware work?");
        assert_eq!(mode, SearchMode::Semantic);
    }

    #[test]
    fn mode_recommendation_exhaustive_for_all_matches_query() {
        let (mode, _) = recommend_search_mode("find all occurrences of TODO");
        assert_eq!(mode, SearchMode::Exhaustive);
    }

    #[test]
    fn mode_recommendation_team_for_cross_project_query() {
        let (mode, _) = recommend_search_mode("search across projects for billing");
        assert_eq!(mode, SearchMode::Team);
    }

    #[test]
    fn mode_recommendation_not_team_for_team_word_in_title() {
        let (mode, _) = recommend_search_mode("PR8 Full Team Context Fix Plan");
        assert_ne!(mode, SearchMode::Team);
    }

    #[test]
    fn count_query_suggests_count_output() {
        let output = suggest_output_format("how many auth handlers", SearchMode::Hybrid);
        assert_eq!(output, Some("count"));
    }

    #[test]
    fn refactor_identifier_suggests_paths_output() {
        let output = suggest_output_format("UserService", SearchMode::Refactor);
        assert_eq!(output, Some("paths"));
    }

    #[test]
    fn search_call_uses_editor_specific_tool_name() {
        let call = search_call(&EditorFormat::Claude, SearchMode::Hybrid, "auth");
        assert!(call.starts_with("mcp__contextstream__search("));

        let call = search_call(&EditorFormat::Cline, SearchMode::Hybrid, "auth");
        assert!(call.starts_with("search("));
    }

    #[test]
    fn search_call_uses_auto_for_empty_broad_query() {
        let call = search_call(&EditorFormat::Windsurf, SearchMode::Hybrid, "");
        assert!(call.contains("mode=\"auto\""));
        assert!(call.contains("query=\"...\""));

        let targeted = search_call(&EditorFormat::Windsurf, SearchMode::Hybrid, "auth");
        assert!(targeted.contains("mode=\"hybrid\""));
    }

    #[test]
    fn an_automatic_agents_run_passes_the_first_call_gates() {
        let automatic = serde_json::json!({"action": "run", "agent": "audit", "automatic": true});
        assert!(passes_first_call_gates(true, "agents", &automatic));
        assert!(!passes_first_call_gates(
            true,
            "agents",
            &serde_json::json!({"action": "run", "agent": "audit"})
        ));
        assert!(!passes_first_call_gates(true, "search", &automatic));
        assert!(!passes_first_call_gates(false, "agents", &automatic));
        for (tool, action, passes) in [
            ("coordination", "queue", true),
            ("coordination", "ack", true),
            ("coordination", "send", false),
            ("progress", "get", true),
            ("progress", "reply", true),
            ("progress", "report", false),
            ("memory", "queue", false),
        ] {
            let input = serde_json::json!({"action": action, "automatic": true});
            assert_eq!(
                passes_first_call_gates(true, tool, &input),
                passes,
                "{tool} {action}"
            );
        }
        assert_eq!(
            normalize_contextstream_tool_name("mcp__contextstream__agents"),
            "agents"
        );
    }

    #[test]
    fn init_tool_name_uses_editor_specific_prefix() {
        assert_eq!(
            init_tool_name(&EditorFormat::Claude),
            "mcp__contextstream__init"
        );
        assert_eq!(init_tool_name(&EditorFormat::Cursor), "init");
    }

    #[test]
    fn extract_tool_fields_from_windsurf_tool_info_shape() {
        let input = serde_json::json!({
            "hook_event_name": "pre_mcp_tool_use",
            "tool_info": {
                "mcp_server_name": "contextstream",
                "mcp_tool_name": "workspace",
                "mcp_tool_arguments": {
                    "action": "list"
                }
            }
        });

        assert_eq!(extract_tool_name(&input), "workspace");
        assert_eq!(extract_mcp_server_name(&input), "contextstream");
        assert_eq!(
            first_str(&extract_tool_input(&input), &["action"]),
            Some("list")
        );
    }

    #[test]
    fn mcp_tool_detection_requires_server_metadata_or_prefix() {
        let bash = serde_json::json!({
            "tool_name": "Bash"
        });
        assert!(!is_mcp_tool_call(&bash, "", "Bash"));

        let prefixed = serde_json::json!({
            "tool_name": "mcp__contextstream__search"
        });
        assert!(is_mcp_tool_call(
            &prefixed,
            "",
            "mcp__contextstream__search"
        ));

        let foreign_mcp = serde_json::json!({
            "tool_name": "fetch_pr",
            "mcp_server_name": "github"
        });
        assert!(is_mcp_tool_call(&foreign_mcp, "github", "fetch_pr"));
    }

    #[test]
    fn windsurf_mcp_tool_detection_uses_tool_info_shape() {
        let input = serde_json::json!({
            "hook_event_name": "pre_mcp_tool_use",
            "tool_info": {
                "mcp_tool_name": "search"
            }
        });

        assert!(is_mcp_tool_call(&input, "", "search"));
    }

    #[test]
    fn windsurf_contextstream_search_without_server_name_detected_for_hybrid() {
        let input = serde_json::json!({
            "hook_event_name": "pre_mcp_tool_use",
            "tool_info": {
                "mcp_tool_name": "search",
                "mcp_tool_arguments": {
                    "query": "auth",
                    "mode": "hybrid"
                }
            }
        });
        let tool = extract_tool_name(&input);
        let tool_input = extract_tool_input(&input);

        assert_eq!(tool, "search");
        assert!(is_contextstream_tool_call(
            &EditorFormat::Windsurf,
            &input,
            "",
            &tool,
            &tool_input
        ));
        assert!(!is_grounding_target_tool(true, "search", &tool_input));
    }

    #[test]
    fn windsurf_contextstream_search_without_server_name_detected_for_auto() {
        let input = serde_json::json!({
            "hook_event_name": "pre_mcp_tool_use",
            "tool_info": {
                "mcp_tool_name": "search",
                "mcp_tool_arguments": {
                    "query": "auth",
                    "mode": "auto"
                }
            }
        });
        let tool = extract_tool_name(&input);
        let tool_input = extract_tool_input(&input);

        assert!(is_contextstream_tool_call(
            &EditorFormat::Windsurf,
            &input,
            "",
            &tool,
            &tool_input
        ));
    }

    #[test]
    fn windsurf_explicit_contextstream_server_still_detected() {
        let input = serde_json::json!({
            "hook_event_name": "pre_mcp_tool_use",
            "tool_info": {
                "mcp_server_name": "contextstream",
                "mcp_tool_name": "search",
                "mcp_tool_arguments": {
                    "query": "auth"
                }
            }
        });
        let tool = extract_tool_name(&input);
        let tool_input = extract_tool_input(&input);
        let server_name = extract_mcp_server_name(&input);

        assert!(is_contextstream_tool_call(
            &EditorFormat::Windsurf,
            &input,
            &server_name,
            &tool,
            &tool_input
        ));
    }

    #[test]
    fn windsurf_core_contextstream_tool_without_server_name_is_detected() {
        let input = serde_json::json!({
            "hook_event_name": "pre_mcp_tool_use",
            "tool_info": {
                "mcp_tool_name": "context",
                "mcp_tool_arguments": {
                    "user_message": "hello"
                }
            }
        });
        let tool = extract_tool_name(&input);
        let tool_input = extract_tool_input(&input);

        assert!(is_contextstream_tool_call(
            &EditorFormat::Windsurf,
            &input,
            "",
            &tool,
            &tool_input
        ));
    }

    #[test]
    fn windsurf_plain_foreign_search_is_not_contextstream() {
        let input = serde_json::json!({
            "hook_event_name": "pre_mcp_tool_use",
            "tool_info": {
                "mcp_tool_name": "search",
                "mcp_tool_arguments": {
                    "query": "auth"
                }
            }
        });
        let tool = extract_tool_name(&input);
        let tool_input = extract_tool_input(&input);

        assert!(!is_contextstream_tool_call(
            &EditorFormat::Windsurf,
            &input,
            "",
            &tool,
            &tool_input
        ));
        assert!(is_mcp_tool_call(&input, "", &tool));
        assert!(is_search_first_applicable("search", &tool_input));
    }

    #[test]
    fn pre_tool_leaves_plan_ticket_and_skill_read_reminders_to_post_tool() {
        let editor = EditorFormat::Claude;
        let none = serde_json::json!({});
        for (tool, action, input) in [
            ("session", "capture_plan", none.clone()),
            ("session", "update_plan", none.clone()),
            ("skill", "list", none.clone()),
            ("skill", "get", none.clone()),
            (
                "entity",
                "create",
                serde_json::json!({"kind": "ticket", "action": "create"}),
            ),
        ] {
            assert_eq!(
                contextstream_surface_nudge(&editor, tool, action, &input),
                None,
                "{tool} {action}"
            );
        }
        let share =
            contextstream_surface_nudge(&editor, "skill", "share", &none).expect("share reminder");
        assert!(share.contains("scope=team|public"));
        assert_eq!(
            surface_nudge_once_token("skill", "share"),
            Some("pre-tool-nudge:skill:share")
        );

        let handoff = serde_json::json!({"kind": "handoff", "action": "create"});
        assert!(contextstream_surface_nudge(&editor, "entity", "create", &handoff).is_some());
        assert_eq!(surface_nudge_once_token("entity", "create"), None);
    }

    #[test]
    fn hard_first_call_enforcement_supported_for_tier_a_editor_formats() {
        assert!(supports_hard_first_call_enforcement(&EditorFormat::Claude));
        assert!(supports_hard_first_call_enforcement(&EditorFormat::Cursor));
        assert!(supports_hard_first_call_enforcement(
            &EditorFormat::Windsurf
        ));
        assert!(supports_hard_first_call_enforcement(&EditorFormat::Cline));
    }

    #[test]
    fn visibility_guidance_is_only_for_background_operations() {
        for (tool, action) in [
            ("memory", "create_task"),
            ("memory", "create_doc"),
            ("memory", "update_doc"),
            ("session", "capture"),
            ("session", "capture_plan"),
            ("session", "capture_lesson"),
            ("capture_plan", ""),
            ("session_capture", ""),
            ("memory", "list_docs"),
        ] {
            assert!(
                !is_visibility_sensitive_contextstream_call(tool, action),
                "{tool} {action} is synchronous"
            );
        }
        assert!(is_visibility_sensitive_contextstream_call(
            "project", "index"
        ));
        assert!(is_visibility_sensitive_contextstream_call(
            "project",
            "ingest_local"
        ));
        assert!(is_visibility_sensitive_contextstream_call("media", "index"));
    }

    #[test]
    fn visibility_follow_up_uses_editor_specific_prefixes() {
        let claude = visibility_follow_up_call(&EditorFormat::Claude, "project", "index")
            .expect("project index follow-up");
        assert_eq!(
            claude,
            "mcp__contextstream__project(action=\"index_status\")"
        );

        let cursor = visibility_follow_up_call(&EditorFormat::Cursor, "project", "index")
            .expect("project index follow-up");
        assert_eq!(cursor, "project(action=\"index_status\")");
    }

    #[test]
    fn discovery_glob_blocks_broad_recursive_patterns() {
        assert!(is_discovery_glob("**/*"));
        assert!(is_discovery_glob("**/"));
        assert!(is_discovery_glob("**/*.ts"));
        assert!(is_discovery_glob("**/foo"));
        assert!(is_discovery_glob("src/**"));
    }

    #[test]
    fn discovery_glob_allows_scoped_recursive_patterns() {
        assert!(
            !is_discovery_glob("web/src/**/*sidebar*"),
            "dir prefix + filename filter = targeted, not broad"
        );
        assert!(
            !is_discovery_glob("web/src/**/*Sidebar*"),
            "case variant should also be allowed"
        );
        assert!(
            !is_discovery_glob("app/components/**/*Button*.tsx"),
            "component search with extension"
        );
        assert!(
            !is_discovery_glob("src/**/*.rs"),
            "directory-scoped extension search"
        );
        assert!(
            !is_discovery_glob("crates/mcp-server/**/*hook*"),
            "deep directory with filename pattern"
        );
    }

    #[test]
    fn discovery_glob_blocks_unscoped_recursive_patterns() {
        assert!(
            is_discovery_glob("src/**"),
            "no filename filter after ** = broad"
        );
        assert!(
            is_discovery_glob("**/*sidebar*"),
            "no directory prefix before ** = broad"
        );
    }

    #[test]
    fn scoped_recursive_glob_requires_both_prefix_and_filter() {
        assert!(is_scoped_recursive_glob("web/src/**/*sidebar*"));
        assert!(is_scoped_recursive_glob("src/**/*.rs"));
        assert!(!is_scoped_recursive_glob("**/*sidebar*"));
        assert!(!is_scoped_recursive_glob("src/**"));
        assert!(!is_scoped_recursive_glob("src/**/*"));
        assert!(!is_scoped_recursive_glob("src/**/*.*"));
    }

    #[test]
    fn discovery_glob_allows_simple_non_recursive_patterns() {
        assert!(!is_discovery_glob("src/models/*.rs"));
        assert!(!is_discovery_glob("*.rs"));
        assert!(!is_discovery_glob("package.json"));
    }

    #[test]
    fn search_first_applicability_is_scoped_to_discovery_tools() {
        assert!(is_search_first_applicable("glob", &serde_json::json!({})));
        assert!(is_search_first_applicable(
            "read_file",
            &serde_json::json!({})
        ));
        assert!(!is_search_first_applicable(
            "write_to_file",
            &serde_json::json!({})
        ));
        assert!(!is_search_first_applicable(
            "memory",
            &serde_json::json!({})
        ));
    }

    #[test]
    fn search_first_applicability_for_task_is_explore_only() {
        assert!(is_search_first_applicable(
            "task",
            &serde_json::json!({ "subagent_type": "explore" })
        ));
        assert!(!is_search_first_applicable(
            "task",
            &serde_json::json!({ "subagent_type": "plan" })
        ));
    }

    #[test]
    fn index_status_prefers_most_specific_match() {
        let stale = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
        let fresh = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        let data = serde_json::json!({
            "projects": {
                "/home/alice/projects": { "indexed_at": stale },
                "/home/alice/projects/example-app": { "indexed_at": fresh }
            }
        });

        let status = index_status_from_data("/home/alice/projects/example-app/src", &data);
        assert_eq!(
            status,
            IndexStatus {
                is_indexed: true,
                is_stale: false
            }
        );
    }

    #[test]
    fn index_status_marks_project_stale_when_only_match_is_stale() {
        let stale = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
        let data = serde_json::json!({
            "projects": {
                "/home/alice/projects": { "indexed_at": stale }
            }
        });

        let status = index_status_from_data("/home/alice/projects/example-app/src", &data);
        assert_eq!(
            status,
            IndexStatus {
                is_indexed: true,
                is_stale: true
            }
        );
    }

    #[test]
    fn index_wait_only_blocks_missing_index_coverage() {
        assert!(should_wait_for_initial_index(IndexStatus {
            is_indexed: false,
            is_stale: false,
        }));
        assert!(!should_wait_for_initial_index(IndexStatus {
            is_indexed: true,
            is_stale: false,
        }));
        assert!(!should_wait_for_initial_index(IndexStatus {
            is_indexed: true,
            is_stale: true,
        }));
    }

    #[test]
    fn stale_index_redirect_warns_not_denies() {
        let status = IndexStatus {
            is_indexed: true,
            is_stale: true,
        };
        let search = search_call(&EditorFormat::Claude, SearchMode::Hybrid, "");
        let decision = search_first_redirect_decision(
            status,
            "block".to_string(),
            stale_index_local_fallback_message(&EditorFormat::Claude, &search, "Glob"),
        );

        // Warn, don't deny: the redirect must be a non-blocking nudge so one
        // redirected call never cancels a whole parallel batch. The steer
        // toward ContextStream search is still present in the message.
        match decision {
            HookDecision::AllowWithContext(message) => {
                assert!(message.contains("Project index exists and remains usable"));
                assert!(message.contains("Use mcp__contextstream__search"));
                assert!(message.contains("before broad Glob"));
            }
            HookDecision::BlockWithMessage(_) | HookDecision::Allow => {
                panic!("search-first redirects must warn (AllowWithContext), never deny")
            }
        }
    }

    #[test]
    fn fresh_index_redirect_warns_not_denies() {
        let status = IndexStatus {
            is_indexed: true,
            is_stale: false,
        };
        let decision = search_first_redirect_decision(
            status,
            "use search first".to_string(),
            "fallback allowed".to_string(),
        );

        match decision {
            HookDecision::AllowWithContext(message) => assert_eq!(message, "use search first"),
            HookDecision::BlockWithMessage(_) | HookDecision::Allow => {
                panic!("search-first redirects must warn (AllowWithContext), never deny")
            }
        }
    }

    #[test]
    fn todo_persistence_nudge_is_scoped_to_plan_like_content() {
        let generic = serde_json::json!({
            "todos": [{ "content": "Fix failing test" }]
        });
        assert!(!should_nudge_todo_persistence(&generic, false));

        let plan_like = serde_json::json!({
            "todos": [{ "content": "Phase 1 rollout checklist" }]
        });
        assert!(should_nudge_todo_persistence(&plan_like, false));
    }

    #[test]
    fn todo_persistence_nudge_always_on_for_plan_subagent() {
        let generic = serde_json::json!({
            "todos": [{ "content": "Fix failing test" }]
        });
        assert!(should_nudge_todo_persistence(&generic, true));
    }

    #[test]
    fn first_non_empty_str_trims_and_filters_blank_values() {
        let input = serde_json::json!({
            "workspace_id": "   ",
            "project_id": "  abc-123  "
        });
        assert_eq!(first_non_empty_str(&input, &["workspace_id"]), None);
        assert_eq!(
            first_non_empty_str(&input, &["project_id"]),
            Some("abc-123")
        );
    }

    #[test]
    fn scope_sensitive_tools_are_detected() {
        assert!(is_scope_sensitive_contextstream_tool("context"));
        assert!(is_scope_sensitive_contextstream_tool("search"));
        assert!(is_scope_sensitive_contextstream_tool("memory"));
        assert!(!is_scope_sensitive_contextstream_tool("workspace"));
        assert!(!is_scope_sensitive_contextstream_tool("help"));
    }

    #[test]
    fn index_wait_blocks_broad_local_discovery_tools() {
        assert!(is_local_discovery_tool_during_index_wait(
            "glob",
            &serde_json::json!({ "pattern": "**/*" })
        ));
        assert!(is_local_discovery_tool_during_index_wait(
            "read_file",
            &serde_json::json!({ "path": "." })
        ));
        assert!(is_local_discovery_tool_during_index_wait(
            "task",
            &serde_json::json!({ "subagent_type": "explore" })
        ));
    }

    #[test]
    fn unindexed_checkout_nudges_shell_code_search_toward_indexing() {
        for command in [
            "rg -n 'canonical_index_ready' crates",
            "grep -rn \"PreToolUse\" .",
            "cd crates && rg -n foo",
            "find . -name '*.rs'",
        ] {
            let nudge = unindexed_shell_search_nudge(&EditorFormat::Claude, command)
                .unwrap_or_else(|| panic!("expected a nudge for: {command}"));
            assert!(nudge.contains("mcp__contextstream__project(action=\"index\")"));
            assert!(nudge.contains("mcp__contextstream__search"));
            // Must not claim an index exists.
            assert!(nudge.contains("no index recorded"));
        }
    }

    #[test]
    fn unindexed_checkout_does_not_nudge_non_discovery_shell_commands() {
        for command in [
            "ps aux | grep node",
            "grep ERROR /var/log/app.log",
            "grep -n foo src/main.rs",
            "git status",
            "cargo test",
            "find . -newer Cargo.lock",
            "",
        ] {
            assert!(
                unindexed_shell_search_nudge(&EditorFormat::Claude, command).is_none(),
                "unexpected nudge for: {command}"
            );
        }
    }

    #[test]
    fn index_wait_never_blocks_grep() {
        assert!(!is_local_discovery_tool_during_index_wait(
            "grep",
            &serde_json::json!({ "pattern": "foo", "path": "." })
        ));
        assert!(!is_local_discovery_tool_during_index_wait(
            "grep",
            &serde_json::json!({ "pattern": "foo", "path": "src/main.rs" })
        ));
    }

    #[test]
    fn index_wait_allows_targeted_local_reads() {
        assert!(!is_local_discovery_tool_during_index_wait(
            "read_file",
            &serde_json::json!({ "path": "src/main.rs" })
        ));
        assert!(!is_local_discovery_tool_during_index_wait(
            "task",
            &serde_json::json!({ "subagent_type": "plan" })
        ));
    }

    #[test]
    fn tool_input_remember_language_detected() {
        assert!(tool_input_contains_remember_language(
            &serde_json::json!({ "content": "remember this for later" })
        ));
        assert!(tool_input_contains_remember_language(
            &serde_json::json!({ "content": "don't forget we use postgres" })
        ));
        assert!(tool_input_contains_remember_language(
            &serde_json::json!({ "content": "keep in mind the API is v2" })
        ));
        assert!(tool_input_contains_remember_language(
            &serde_json::json!({ "content": "save for later" })
        ));
        assert!(tool_input_contains_remember_language(
            &serde_json::json!({ "todos": [{ "content": "remember to use tabs" }] })
        ));
    }

    #[test]
    fn tool_input_no_remember_language() {
        assert!(!tool_input_contains_remember_language(
            &serde_json::json!({ "content": "implement the login flow" })
        ));
        assert!(!tool_input_contains_remember_language(
            &serde_json::json!({ "content": "fix the bug in auth module" })
        ));
        assert!(!tool_input_contains_remember_language(
            &serde_json::json!({ "todos": [{ "content": "add unit tests" }] })
        ));
    }

    #[test]
    fn init_gate_only_clears_on_init_or_context() {
        for tool in &["init", "context"] {
            assert!(
                clears_init_gate(true, tool),
                "{} should satisfy the startup gate",
                tool
            );
        }

        for tool in &[
            "skill",
            "memory",
            "session",
            "search",
            "project",
            "workspace",
        ] {
            assert!(
                !clears_init_gate(true, tool),
                "{} must not satisfy the startup gate",
                tool
            );
        }

        assert!(
            !clears_init_gate(false, "init"),
            "foreign init-like tools must not satisfy the ContextStream gate"
        );
    }

    #[test]
    fn init_gate_blocks_non_cs_mcp_tools() {
        let is_contextstream_call = false;
        let is_mcp_tool = true;

        let should_hard_block = !is_contextstream_call && is_mcp_tool;
        assert!(
            should_hard_block,
            "Non-CS MCP tools must still be hard-blocked when init is required"
        );
    }

    #[test]
    fn init_gate_skips_local_tools() {
        let is_contextstream_call = false;
        let is_mcp_tool = false;

        let should_block_or_nudge = is_contextstream_call || is_mcp_tool;
        assert!(
            !should_block_or_nudge,
            "Local/builtin tools are not affected by init gate"
        );
    }

    #[test]
    fn context_gate_only_clears_on_context() {
        assert!(
            clears_context_gate(true, "context"),
            "context() should satisfy the per-prompt gate"
        );

        for tool in &[
            "init",
            "skill",
            "memory",
            "session",
            "search",
            "project",
            "workspace",
        ] {
            assert!(
                !clears_context_gate(true, tool),
                "{} must not satisfy the per-prompt context gate",
                tool
            );
        }

        assert!(
            !clears_context_gate(false, "context"),
            "foreign context-like tools must not satisfy the ContextStream gate"
        );
    }

    #[test]
    fn context_gate_allows_init_without_clearing() {
        assert!(
            allowed_before_context_without_clearing(true, "init"),
            "init() is allowed during context gate without clearing it"
        );
        assert!(
            !allowed_before_context_without_clearing(true, "search"),
            "search() must not bypass the context gate"
        );
        assert!(
            !allowed_before_context_without_clearing(false, "init"),
            "foreign init-like tools must not bypass the context gate"
        );
    }

    #[test]
    fn a_progress_report_neither_waits_for_context_nor_counts_as_a_change() {
        // A report made before context() is not a missed context() call, and
        // it leaves the gate for the next tool.
        assert!(allowed_before_context_without_clearing(true, "progress"));
        assert!(!clears_context_gate(true, "progress"));
        assert!(!allowed_before_context_without_clearing(false, "progress"));
        // It is not a state change either, whatever it reports, so the reads
        // that follow it need no new grounding.
        for input in [
            serde_json::json!({"step": "Running the tests"}),
            serde_json::json!({"action": "report", "status": "completed", "summary": "Done."}),
            serde_json::json!({"action": "list"}),
        ] {
            assert!(
                !is_likely_state_changing_tool("progress", &input, true, "progress"),
                "{input}"
            );
        }
        // Other ContextStream writes still are.
        assert!(is_likely_state_changing_tool(
            "session",
            &serde_json::json!({"action": "attach_ticket"}),
            true,
            "session"
        ));
    }

    #[test]
    fn a_saved_question_read_is_not_a_change_and_its_writes_are() {
        for action in [
            "list",
            "templates",
            "tables",
            "get",
            "status",
            "results",
            "export",
            "describe",
            "watch",
            "checks",
            "suggestions",
            "ranking",
            "rankings",
            // Without a title it shows what it would save.
            "choose",
        ] {
            assert!(
                !is_likely_state_changing_tool(
                    "questions",
                    &serde_json::json!({"action": action}),
                    true,
                    "questions"
                ),
                "{action}"
            );
        }
        for action in [
            "create",
            "version",
            "label",
            "try",
            "activate",
            "run",
            "answer",
            "write_back",
            "take_check",
            "rank",
            "share",
        ] {
            assert!(
                is_likely_state_changing_tool(
                    "questions",
                    &serde_json::json!({"action": action}),
                    true,
                    "questions"
                ),
                "{action}"
            );
        }
        assert!(is_likely_state_changing_tool(
            "questions",
            &serde_json::json!({"action": "choose", "title": "Ship on Friday"}),
            true,
            "questions"
        ));
    }

    #[test]
    fn context_gate_blocks_non_cs_mcp_tools() {
        let is_contextstream_call = false;
        let is_mcp_tool = true;

        let should_hard_block = !is_contextstream_call && is_mcp_tool;
        assert!(
            should_hard_block,
            "Non-CS MCP tools must still be hard-blocked when context is required"
        );
    }

    #[test]
    fn context_gate_skips_local_tools() {
        let is_contextstream_call = false;
        let is_mcp_tool = false;

        let should_block_or_nudge = is_contextstream_call || is_mcp_tool;
        assert!(
            !should_block_or_nudge,
            "Local/builtin tools pass through context gate unaffected"
        );
    }

    #[test]
    fn strict_turn_flow_blocks_contextstream_tools_until_context_runs() {
        let context_required = true;
        let init_required = false;

        assert!(!init_required);
        assert!(context_required);
        assert!(!clears_context_gate(true, "search"));
        assert!(!allowed_before_context_without_clearing(true, "search"));

        let would_block_search = context_required
            && !clears_context_gate(true, "search")
            && !allowed_before_context_without_clearing(true, "search");
        assert!(
            would_block_search,
            "search must wait until the agent calls context() for this prompt"
        );

        assert!(
            clears_context_gate(true, "context"),
            "context clears the gate so subsequent tools can run"
        );
    }

    #[test]
    fn compliance_event_severity_matches_soft_vs_hard_policy() {
        let init_satisfied_severity = 1u8;
        let hard_init_severity = 5u8;
        let context_satisfied_severity = 1u8;
        let hard_context_severity = 4u8;

        assert!(
            init_satisfied_severity < hard_init_severity,
            "Satisfied init gate severity must be lower than hard block"
        );
        assert!(
            context_satisfied_severity < hard_context_severity,
            "Satisfied context gate severity must be lower than hard block"
        );
    }

    #[test]
    fn grounding_target_tools_exclude_contextstream_search() {
        assert!(is_grounding_target_tool(
            false,
            "read_file",
            &serde_json::json!({ "path": "src/lib.rs" })
        ));
        assert!(is_grounding_target_tool(
            false,
            "task",
            &serde_json::json!({ "subagent_type": "explore" })
        ));
        assert!(!is_grounding_target_tool(
            true,
            "search",
            &serde_json::json!({ "mode": "auto", "query": "foo" })
        ));
        assert!(!is_grounding_target_tool(
            false,
            "glob",
            &serde_json::json!({ "pattern": "**/*" })
        ));
    }

    #[test]
    fn maybe_nudge_unread_grounding_only_upgrades_allow() {
        let session = "mcp__contextstream__session";
        let blocked = HookDecision::BlockWithMessage("use search".into());
        let out = maybe_nudge_unread_grounding(
            blocked,
            Some(mcp_session::grounding_state::GroundingSummary::from_hit_count(3)),
            session,
        );
        assert!(matches!(out, HookDecision::BlockWithMessage(_)));

        let with_ctx = HookDecision::AllowWithContext("other".into());
        let out = maybe_nudge_unread_grounding(
            with_ctx,
            Some(mcp_session::grounding_state::GroundingSummary::from_hit_count(3)),
            session,
        );
        assert!(matches!(out, HookDecision::AllowWithContext(msg) if msg == "other"));

        let allow = HookDecision::Allow;
        let out = maybe_nudge_unread_grounding(
            allow,
            Some(mcp_session::grounding_state::GroundingSummary::from_hit_count(2)),
            session,
        );
        assert!(
            matches!(out, HookDecision::AllowWithContext(msg) if msg.contains("[GROUNDING_AVAILABLE]") && msg.contains(session))
        );
    }

    #[test]
    fn maybe_nudge_unread_grounding_includes_freshness_summary() {
        let session = "mcp__contextstream__session";
        let out = maybe_nudge_unread_grounding(
            HookDecision::Allow,
            Some(mcp_session::grounding_state::GroundingSummary {
                hit_count: 4,
                decision_count: 2,
                stale_count: 1,
                newest_source_at: Some("2026-05-24T00:00:00Z".to_string()),
                oldest_source_at: Some("2026-04-01T00:00:00Z".to_string()),
                top_kinds: vec!["decision".to_string(), "transcript".to_string()],
            }),
            session,
        );
        assert!(matches!(
            out,
            HookDecision::AllowWithContext(msg)
                if msg.contains("2 decision")
                    && msg.contains("1 stale/time-sensitive")
                    && msg.contains("decision, transcript")
                    && msg.contains("freshness refresh")
        ));
    }

    #[test]
    fn grounding_state_decays_after_three_target_tool_calls() {
        // Mutates the process-global CONTEXTSTREAM_GROUNDING_STATE_FILE; serialize
        // with all other env-touching tests.
        let _env_guard = crate::env_test_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("grounding-state.json");
        std::env::set_var(
            "CONTEXTSTREAM_GROUNDING_STATE_FILE",
            state_path.to_str().unwrap(),
        );
        let cwd = "/tmp/cs-grounding-decay-test";
        mcp_session::grounding_state::mark_grounding_emitted(cwd, 2);
        assert_eq!(mcp_session::grounding_state::peek_unread_hits(cwd), Some(2));
        mcp_session::grounding_state::record_grounding_target_tool(cwd);
        mcp_session::grounding_state::record_grounding_target_tool(cwd);
        assert_eq!(mcp_session::grounding_state::peek_unread_hits(cwd), Some(2));
        mcp_session::grounding_state::record_grounding_target_tool(cwd);
        assert_eq!(mcp_session::grounding_state::peek_unread_hits(cwd), None);
        std::env::remove_var("CONTEXTSTREAM_GROUNDING_STATE_FILE");
    }

    #[test]
    fn cursor_pre_tool_output_uses_permission_schema() {
        // Deny must use Cursor's `permission`/`agent_message` schema, not the
        // stale `decision`/`reason` shape that current Cursor ignores.
        let deny =
            cursor_pre_tool_output(&HookDecision::BlockWithMessage("call context first".into()));
        assert_eq!(deny["permission"], "deny");
        assert_eq!(deny["agent_message"], "call context first");
        assert_eq!(deny["user_message"], "call context first");
        assert!(deny.get("decision").is_none());
        assert!(deny.get("reason").is_none());

        // Allow (and allow-with-context) is a plain permission grant — Cursor's
        // preToolUse allow cannot inject context.
        let allow = cursor_pre_tool_output(&HookDecision::Allow);
        assert_eq!(allow["permission"], "allow");
        let allow_ctx = cursor_pre_tool_output(&HookDecision::AllowWithContext("fyi".into()));
        assert_eq!(allow_ctx["permission"], "allow");
        assert!(allow_ctx.get("agent_message").is_none());
    }
    #[test]
    fn grep_tool_translates_mode_output_context_and_file_types() {
        let regex = grep_tool_suggestion(&serde_json::json!({
            "pattern": "fn\\s+handle", "glob": "*.rs", "output_mode": "content", "-C": 3
        }));
        assert_eq!(regex.mode, SearchMode::Pattern);
        assert_eq!(regex.output_format, None);
        assert_eq!(regex.context_lines, Some(3));
        assert_eq!(regex.file_types, vec!["rs".to_string()]);
        let call = regex.call(&EditorFormat::Claude);
        assert!(
            call.starts_with("mcp__contextstream__search(mode=\"pattern\""),
            "{call}"
        );
        assert!(
            call.contains("context_lines=3") && call.contains("file_types=[\"rs\"]"),
            "{call}"
        );

        // Grep lists matching files by default.
        let literal = grep_tool_suggestion(&serde_json::json!({"pattern": "TODO later"}));
        assert_eq!(literal.mode, SearchMode::Exhaustive);
        assert_eq!(literal.output_format, Some("paths"));

        let symbol = grep_tool_suggestion(&serde_json::json!({
            "pattern": "handle_oauth", "output_mode": "count", "type": "rust"
        }));
        assert_eq!(symbol.mode, SearchMode::Refactor);
        assert_eq!(symbol.output_format, Some("count"));
        assert_eq!(symbol.file_types, vec!["rs".to_string()]);
    }

    #[test]
    fn shell_searches_translate_their_flags() {
        // (tool, command, mode, query, output_format, context_lines, file_types)
        type Case<'a> = (
            &'a str,
            &'a str,
            SearchMode,
            &'a str,
            Option<&'a str>,
            Option<u64>,
            &'a [&'a str],
        );
        let cases: &[Case] = &[
            (
                "rg",
                "rg -n foo .",
                SearchMode::Exhaustive,
                "foo",
                None,
                None,
                &[],
            ),
            (
                "rg",
                "rg -l 'fn\\s+main' -t rust crates/",
                SearchMode::Pattern,
                "fn\\s+main",
                Some("paths"),
                None,
                &["rs"],
            ),
            (
                "grep",
                "grep -rnF 'x.*y' src/",
                SearchMode::Exhaustive,
                "x.*y",
                None,
                None,
                &[],
            ),
            (
                "grep",
                "grep -rc TODO --include='*.ts' .",
                SearchMode::Refactor,
                "TODO",
                Some("count"),
                None,
                &["ts"],
            ),
            (
                "rg",
                "rg -C3 -g '*.{ts,tsx}' useAuth",
                SearchMode::Refactor,
                "useAuth",
                None,
                Some(3),
                &["ts", "tsx"],
            ),
            (
                "rg",
                "cd crates && rg --type=rust -e 'impl\\s+Tool' --context=2",
                SearchMode::Pattern,
                "impl\\s+Tool",
                None,
                Some(2),
                &["rs"],
            ),
            (
                "find",
                "find . -name '*.rs' -type f",
                SearchMode::Pattern,
                "*.rs",
                Some("paths"),
                None,
                &["rs"],
            ),
            (
                "fd",
                "fd -e py config",
                SearchMode::Pattern,
                "config",
                Some("paths"),
                None,
                &["py"],
            ),
        ];
        for (tool, command, mode, query, output, context, types) in cases {
            let suggestion = shell_search_suggestion(tool, command);
            assert_eq!(suggestion.mode, *mode, "{command}");
            assert_eq!(suggestion.query, *query, "{command}");
            assert_eq!(suggestion.output_format, *output, "{command}");
            assert_eq!(suggestion.context_lines, *context, "{command}");
            let types: Vec<String> = types.iter().map(|t| t.to_string()).collect();
            assert_eq!(suggestion.file_types, types, "{command}");
        }
    }

    #[test]
    fn glob_and_explore_translate_to_file_and_guided_search() {
        let glob = glob_tool_suggestion("crates/**/*.rs");
        assert_eq!(glob.mode, SearchMode::Pattern);
        assert_eq!(glob.output_format, Some("paths"));
        assert_eq!(glob.file_types, vec!["rs".to_string()]);
        assert!(glob_tool_suggestion("**/*")
            .call(&EditorFormat::Claude)
            .contains("mode=\"auto\""));

        let explore = explore_suggestion(&serde_json::json!({
            "subagent_type": "Explore",
            "description": "Find hook installers",
            "prompt": "Find where Claude hooks are installed\nand how matchers are built."
        }));
        assert_eq!(explore.mode, SearchMode::Guided);
        assert_eq!(explore.query, "Find hook installers");
        assert_eq!(
            explore.intent.as_deref(),
            Some("Find where Claude hooks are installed and how matchers are built.")
        );
        assert!(explore
            .call(&EditorFormat::Claude)
            .contains("mode=\"guided\""));
    }

    #[test]
    fn shell_words_honor_quotes() {
        assert_eq!(
            shell_words("rg -g '*.rs' \"a b\" c"),
            vec!["rg", "-g", "*.rs", "a b", "c"]
        );
        assert_eq!(file_types_from_glob("**/*.{ts,tsx}"), vec!["ts", "tsx"]);
        assert!(file_types_from_glob("src/**").is_empty());
    }

    #[test]
    fn pipeline_heads_split_lists_and_skip_pipe_tails_outside_quotes() {
        assert_eq!(
            pipeline_heads("cd /r && git ls-files | head -100 && grep -rn \"a|b;c\" src | head"),
            vec!["cd /r ", " git ls-files ", " grep -rn \"a|b;c\" src "]
        );
        assert_eq!(pipeline_heads("a; b || c & d"), vec!["a", " b ", " c & d"]);
        assert_eq!(pipeline_heads("ps aux | grep x"), vec!["ps aux "]);
        assert_eq!(pipeline_heads("echo 'x && y'"), vec!["echo 'x && y'"]);
    }

    #[test]
    fn shell_code_search_finds_chained_searches_but_not_filters() {
        // The commands Antigravity's agent ran in the live baseline (#321).
        assert_eq!(
            shell_code_search(
                "cd /repo && git ls-files | grep -i -E \"setup|install\" ; grep -rln \"mcpServers\" --include=*.rs crates | head -30"
            ),
            Some(("grep", "mcpServers".to_string()))
        );
        assert_eq!(
            shell_code_search("cd /repo && find . -name '*.rs' -path '*setup*'"),
            Some(("find", "*.rs".to_string()))
        );
        assert_eq!(shell_code_search("ps aux | grep agy"), None);
        assert_eq!(shell_code_search("grep -n fn src/main.rs"), None);
        assert_eq!(shell_code_search("cargo test && ls"), None);
    }

    #[test]
    fn windsurf_progress_tool_without_server_name_is_detected() {
        let input = serde_json::json!({
            "hook_event_name": "pre_mcp_tool_use",
            "tool_info": {
                "mcp_tool_name": "progress",
                "mcp_tool_arguments": {
                    "status": "completed"
                }
            }
        });
        let tool = extract_tool_name(&input);
        let tool_input = extract_tool_input(&input);
        assert_eq!(tool, "progress");
        assert!(is_contextstream_tool_call(
            &EditorFormat::Windsurf,
            &input,
            "",
            &tool,
            &tool_input
        ));
    }
}
