//! Search domain tools: semantic, hybrid, keyword, pattern, exhaustive, refactor, team.
//!
//! A line of text is shown beside a place (in the text answer, and as a
//! row's `snippet` in the structured one) only when the tool itself has
//! verified, on the text it is about to show, that the text holds the query
//! the way the mode matches it; otherwise the row is its place only. No
//! fold that "probably" matches stands in for that check:
//!
//! - exhaustive: the literal text the answer matched, as written, or
//!   ignoring case only when the answer says the match ignored case;
//! - refactor: the identifier at identifier boundaries, in one of the
//!   written forms the API's refactor lane builds for it;
//! - a text the API cut (its first 100 characters and `...`) is checked on
//!   the part it sent; a match past the cut, or touching it, leaves the row
//!   its place only, and the answer counts it;
//! - a keyword row the API built as one matching line: the literal text,
//!   as for exhaustive.
//!
//! Exhaustive and refactor rows are the index's answer in every format and
//! however the answer came about (a named mode, auto, a fallback from
//! keyword or hybrid, an escalation): they all go through `settle_line_rows`,
//! which checks the API's own text and nothing else. Nothing between the
//! API's answer and the finished one changes a line row's path, adds,
//! removes or reorders a row, or changes the total: no local refresh,
//! relocation, rewrite of a path by pattern (mirror prefixes), twin removal,
//! file-level fold, pruning by checkout state or by path, re-sorting or disk
//! scan. A path is shown absolute only when the index's own path, joined to
//! the checkout's root, is a file there (the same file); otherwise it stays
//! as the index gave it. The total, counts, next offset and cursor are the
//! API's. Each row shows one text, the same in both halves: the verified
//! line, or a bounded window of it around the verified match, chosen once in
//! `settle_line_rows`; a later cut for size shows the row's place instead of
//! a shorter text. Rows of related projects and linked workspaces are places
//! only in such an answer. Ranked rows (keyword chunks, hybrid, semantic,
//! pattern) keep their preview of the chunk around their place; it is not
//! presented as the matching line. Memory rows are not places in code.

use crate::domains::search_query_kind::{classify_query, quoted_literal, QueryKind};
use async_trait::async_trait;
use mcp_client::stage_timings::{record_stage, record_stage_ms};
use mcp_client::{
    client::{HotPathHintEntry, HotPathsHint},
    CheckoutRoutingScope, ContextStreamClient, GraphDependenciesParams, GraphTarget, IngestFailure,
    IngestLocalParams, RequestOptions, SearchParams, TargetedFileDecision,
};
use mcp_session::{auto_init::resolve_workspace, SessionManager};
use mcp_types::{
    api::{
        CheckoutScopeStatus, Project, ProjectAgentMapResponse, ProjectAgentMapRouteHint,
        SearchIndexTrustEnvelope, SearchResponse, SearchResult,
    },
    tool::{ContentItem, ToolAnnotations, ToolCategory, ToolMetadata, ToolResult},
    Error, ErrorCode, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Cap how long the hybrid endpoint can hold us before we fall back to a
/// faster lane. The server's hybrid p50 is ~350ms; outliers around 1-2s are
/// normal; anything past 12s is almost always a hung path on the LLM
/// normalization or graph-enrichment stage. Falling back to semantic keeps
/// the MCP tool well inside the client's tool-call budget (typically 30s)
/// instead of returning a hard "operation timed out" with no results.
const HYBRID_FAST_FALLBACK: Duration = Duration::from_secs(12);

/// Total MCP-side transport guard for Guided Search. The API owns a stricter
/// 3.5s end-to-end budget (retrieval + Navigator); this extra 1.5s is only
/// network/queueing margin and does not delay normal responses. Retries remain
/// disabled so a stalled request falls back to raw hybrid evidence once.
const GUIDED_SEARCH_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const GUIDED_SEARCH_FALLBACK_RESERVE_MAX: Duration = Duration::from_secs(1);
const GUIDED_SEARCH_FINALIZATION_RESERVE_MAX: Duration = Duration::from_millis(100);
const GUIDED_SEARCH_DEFAULT_LIMIT: usize = 12;
const GUIDED_SEARCH_MAX_LIMIT: usize = 30;

/// Whether CONTEXTSTREAM_DEBUG is set to a truthy value. Gates opt-in
/// diagnostic text (e.g. `[SCOPE_DIAGNOSTICS]`) that would otherwise leak
/// internal state to the agent/user on every call.
fn is_debug_enabled() -> bool {
    matches!(
        std::env::var("CONTEXTSTREAM_DEBUG")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Per-process result cache for `search()`. The short TTL preserves index
/// freshness. A per-caller quota prevents noisy-neighbor eviction, while the
/// larger global bound keeps enough callers warm on the shared HTTP gateway.
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(30);
const SEARCH_CACHE_MAX_ENTRIES: usize = 128;
const SEARCH_CACHE_MAX_ENTRIES_PER_CALLER: usize = 16;

static SEARCH_RESULT_CACHE: OnceLock<crate::domains::result_cache::ResultCache<(String, Value)>> =
    OnceLock::new();
static INDEX_SCOPE_WARNINGS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static ACTIVE_INDEX_INGEST_HOLDS: OnceLock<Mutex<HashMap<(Uuid, String), Instant>>> =
    OnceLock::new();

fn mark_checkout_scope_unconfirmed(mut result: ToolResult) -> ToolResult {
    const NOTE: &str = "[CHECKOUT_SCOPE] Search used canonical project evidence, but the MCP could not derive an exact active-checkout locator. Do not infer that uncommitted worktree changes were included.";
    match result.content.first_mut() {
        Some(ContentItem::Text { text }) => {
            text.push_str("\n\n");
            text.push_str(NOTE);
        }
        _ => result.content.push(ContentItem::text(NOTE)),
    }
    if let Some(object) = result
        .structured_content
        .as_mut()
        .and_then(Value::as_object_mut)
    {
        object.insert("checkout_scope_unconfirmed".to_string(), Value::Bool(true));
        object.insert(
            "checkout_scope_reason".to_string(),
            Value::String("checkout_routing_scope_unavailable".to_string()),
        );
    }
    result
}

#[derive(Clone)]
struct CachedGitOutput {
    stdout: Option<Vec<u8>>,
    refreshed_at: Instant,
    in_flight: bool,
}

static GIT_OUTPUT_CACHE: OnceLock<Mutex<HashMap<(String, String), CachedGitOutput>>> =
    OnceLock::new();

fn git_output_cache() -> &'static Mutex<HashMap<(String, String), CachedGitOutput>> {
    GIT_OUTPUT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn run_git_output_bounded(folder: &str, args: &[&str]) -> Option<Vec<u8>> {
    run_git_output_until(folder, args, Instant::now() + Duration::from_millis(300))
}

/// A git read that is killed, giving `None`, when it has not finished by
/// `deadline`.
fn run_git_output_until(folder: &str, args: &[&str], deadline: Instant) -> Option<Vec<u8>> {
    use std::process::Stdio;

    let mut child = mcp_types::git::command()
        .args(args)
        .current_dir(folder)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child.wait_with_output().ok()?;
                return status.success().then_some(output.stdout);
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
}

/// Return a recent cached git probe and refresh it on a bounded background
/// thread. Git process startup/status can be arbitrarily slow on huge repos,
/// submodules, and network filesystems, so it must never sit on the retrieval
/// critical path.
fn cached_git_output(
    folder_path: &str,
    kind: &'static str,
    args: &'static [&'static str],
    allow_stale: bool,
) -> Option<Vec<u8>> {
    let folder = std::fs::canonicalize(folder_path)
        .unwrap_or_else(|_| PathBuf::from(folder_path))
        .to_string_lossy()
        .to_string();
    let key = (folder.clone(), kind.to_string());
    let mut cache = git_output_cache().lock().ok()?;
    let fresh = cache
        .get(&key)
        .is_some_and(|entry| entry.refreshed_at.elapsed() <= Duration::from_secs(2));
    if fresh {
        return cache.get(&key).and_then(|entry| entry.stdout.clone());
    }
    let stale = cache.get(&key).and_then(|entry| {
        (allow_stale && entry.refreshed_at.elapsed() <= Duration::from_secs(30))
            .then(|| entry.stdout.clone())
            .flatten()
    });
    let already_in_flight = cache.get(&key).is_some_and(|entry| entry.in_flight);
    if !already_in_flight {
        let prior_stdout = cache.get(&key).and_then(|entry| entry.stdout.clone());
        let prior_refreshed_at = cache
            .get(&key)
            .map(|entry| entry.refreshed_at)
            .unwrap_or_else(Instant::now);
        cache.insert(
            key.clone(),
            CachedGitOutput {
                stdout: prior_stdout,
                refreshed_at: prior_refreshed_at,
                in_flight: true,
            },
        );
        std::thread::spawn(move || {
            let stdout = run_git_output_bounded(&folder, args);
            if let Ok(mut cache) = git_output_cache().lock() {
                cache.insert(
                    key,
                    CachedGitOutput {
                        stdout,
                        refreshed_at: Instant::now(),
                        in_flight: false,
                    },
                );
            }
        });
    }
    stale
}

fn search_cache() -> &'static crate::domains::result_cache::ResultCache<(String, Value)> {
    SEARCH_RESULT_CACHE.get_or_init(|| {
        crate::domains::result_cache::ResultCache::new(SEARCH_CACHE_TTL, SEARCH_CACHE_MAX_ENTRIES)
    })
}

fn put_search_cache(cache_key: String, value: (String, Value)) {
    // An answer read through a link to another workspace is not kept (#487).
    if mcp_client::answer_reads_linked_workspaces(&value.1) {
        return;
    }
    let caller_scope = super::atlas_warm_cache::current_caller_cache_scope();
    let Some(caller_identity) = caller_scope.cache_identity() else {
        return;
    };
    search_cache().put_partitioned(
        caller_identity,
        cache_key,
        value,
        SEARCH_CACHE_MAX_ENTRIES_PER_CALLER,
    );
}

fn should_emit_index_scope_warning(
    resolved_project_id: Option<Uuid>,
    indexed_root: &str,
    local_folder: &str,
) -> bool {
    let key = format!(
        "{}|{}|{}",
        resolved_project_id
            .map(|id| id.to_string())
            .unwrap_or_default(),
        indexed_root,
        local_folder
    );
    let warnings = INDEX_SCOPE_WARNINGS.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = warnings.lock().unwrap();
    guard.insert(key)
}

/// Small, dependency-free SHA-256 used for cache identities. These digests are
/// not authentication primitives; SHA-256 is used here because it is stable
/// across processes and makes opaque cursors/handles safe to include without
/// copying their contents into logs or cache keys.
pub(super) fn sha256_hex_bytes(input: &[u8]) -> String {
    const INITIAL: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    const ROUND: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = input.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut state = INITIAL;
    for chunk in padded.chunks_exact(64) {
        let mut schedule = [0u32; 64];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            schedule[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = schedule[index - 15].rotate_right(7)
                ^ schedule[index - 15].rotate_right(18)
                ^ (schedule[index - 15] >> 3);
            let s1 = schedule[index - 2].rotate_right(17)
                ^ schedule[index - 2].rotate_right(19)
                ^ (schedule[index - 2] >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(sum1)
                .wrapping_add(choose)
                .wrapping_add(ROUND[index])
                .wrapping_add(schedule[index]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sum0.wrapping_add(majority);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    state.iter().map(|word| format!("{word:08x}")).collect()
}

fn append_cache_field(buffer: &mut Vec<u8>, name: &str, value: Option<&[u8]>) {
    buffer.extend_from_slice(&(name.len() as u32).to_be_bytes());
    buffer.extend_from_slice(name.as_bytes());
    match value {
        Some(value) => {
            buffer.push(1);
            buffer.extend_from_slice(&(value.len() as u64).to_be_bytes());
            buffer.extend_from_slice(value);
        }
        None => buffer.push(0),
    }
}

fn append_cache_text(buffer: &mut Vec<u8>, name: &str, value: Option<&str>) {
    append_cache_field(buffer, name, value.map(str::as_bytes));
}

#[derive(Debug, Clone)]
struct ResolvedSearchCacheShapers {
    limit: Option<i64>,
    offset: Option<i64>,
    file_types: Vec<String>,
    include_content: Option<bool>,
    include_memory: bool,
    include_vcs: bool,
    output_format: Option<String>,
    context_lines: Option<i64>,
    content_max_chars: i64,
    exact_match_boost: Option<f64>,
    hot_paths_identity: Option<String>,
}

fn hot_paths_cache_identity(hint: Option<&HotPathsHint>) -> Option<String> {
    let hint = hint?;
    let mut canonical = Vec::new();
    append_cache_field(
        &mut canonical,
        "profile_version",
        Some(&hint.profile_version.to_be_bytes()),
    );
    // The ordered path set is the response-shaping identity. Raw activity
    // scores and confidence can change continuously, but tiny magnitude
    // changes do not justify invalidating an otherwise identical warm search
    // result. Membership or rank-order changes still produce a new key.
    for entry in &hint.entries {
        append_cache_text(&mut canonical, "path", Some(&entry.path));
        append_cache_text(&mut canonical, "source", Some(&entry.source));
    }
    Some(sha256_hex_bytes(&canonical))
}

/// Build a canonical cache key for a `search()` call. Scope + every resolved
/// response/ranking-shaping input + index freshness uniquely identifies a
/// cacheable result within the warm window. Length framing prevents delimiter
/// ambiguity and the final SHA-256 digest keeps queries/cursors out of logs.
fn build_search_cache_key_with_tokenizer(
    workspace_id: Option<Uuid>,
    explicit_project_id: Option<Uuid>,
    input: &SearchInput,
    mode: SearchMode,
    resolved_guided_grounding_handle: Option<&str>,
    shapers: &ResolvedSearchCacheShapers,
    index_freshness: Option<chrono::DateTime<chrono::Utc>>,
    checkout_identity: Option<&str>,
    tokenizer_cache_namespace: &str,
) -> String {
    search_cache_key_at(
        workspace_id,
        explicit_project_id,
        input,
        mode,
        resolved_guided_grounding_handle,
        shapers,
        index_freshness,
        checkout_identity,
        tokenizer_cache_namespace,
        mcp_client::knowledge_link_generation(),
    )
}

/// [`build_search_cache_key_with_tokenizer`] at the given count of this
/// process's link changes (`mcp_client::knowledge_link_generation`).
#[allow(clippy::too_many_arguments)]
fn search_cache_key_at(
    workspace_id: Option<Uuid>,
    explicit_project_id: Option<Uuid>,
    input: &SearchInput,
    mode: SearchMode,
    resolved_guided_grounding_handle: Option<&str>,
    shapers: &ResolvedSearchCacheShapers,
    index_freshness: Option<chrono::DateTime<chrono::Utc>>,
    checkout_identity: Option<&str>,
    tokenizer_cache_namespace: &str,
    knowledge_links: u64,
) -> String {
    let workspace = workspace_id.map(|id| id.to_string());
    let project = explicit_project_id.map(|id| id.to_string());
    let limit = shapers.limit.map(|value| value.to_string());
    let offset = shapers.offset.map(|value| value.to_string());
    let context_lines = shapers.context_lines.map(|value| value.to_string());
    let content_max_chars = shapers.content_max_chars.to_string();
    let exact_match_boost = shapers
        .exact_match_boost
        .map(|value| format!("{:016x}", value.to_bits()));
    let index_freshness = index_freshness.map(|value| value.timestamp_millis().to_string());
    let cursor_digest = input
        .cursor
        .as_deref()
        .map(|cursor| sha256_hex_bytes(cursor.as_bytes()));
    let guided_grounding_handle_digest = (mode == SearchMode::Guided)
        .then(|| resolved_guided_grounding_handle.map(|handle| sha256_hex_bytes(handle.as_bytes())))
        .flatten();

    let mut file_types = shapers.file_types.clone();
    file_types.sort();
    file_types.dedup();
    let mut framed_file_types = Vec::new();
    for file_type in &file_types {
        append_cache_text(&mut framed_file_types, "item", Some(file_type));
    }

    let mut framed_vector = Vec::new();
    if let Some(vector) = input.query_vector.as_ref() {
        for value in vector {
            append_cache_field(
                &mut framed_vector,
                "f32",
                Some(&value.to_bits().to_be_bytes()),
            );
        }
    }

    let mut canonical = Vec::new();
    append_cache_text(&mut canonical, "version", Some("search-cache-v6"));
    // What linked workspaces add to an answer follows the links: a change of a link
    // changes the key (#487).
    append_cache_text(
        &mut canonical,
        "knowledge_links",
        Some(&knowledge_links.to_string()),
    );
    append_cache_text(&mut canonical, "workspace_id", workspace.as_deref());
    append_cache_text(&mut canonical, "project_id", project.as_deref());
    append_cache_text(&mut canonical, "query", Some(&input.query));
    append_cache_text(&mut canonical, "intent", input.intent.as_deref());
    append_cache_text(&mut canonical, "mode", Some(mode.as_str()));
    append_cache_text(
        &mut canonical,
        "tokenizer_cache_namespace",
        Some(tokenizer_cache_namespace),
    );
    append_cache_text(&mut canonical, "limit", limit.as_deref());
    append_cache_text(&mut canonical, "offset", offset.as_deref());
    append_cache_text(&mut canonical, "cursor_sha256", cursor_digest.as_deref());
    append_cache_text(
        &mut canonical,
        "guided_grounding_handle_sha256",
        guided_grounding_handle_digest.as_deref(),
    );
    append_cache_field(
        &mut canonical,
        "file_types",
        (!framed_file_types.is_empty()).then_some(framed_file_types.as_slice()),
    );
    append_cache_text(
        &mut canonical,
        "include_content",
        shapers
            .include_content
            .map(|value| if value { "1" } else { "0" }),
    );
    append_cache_text(
        &mut canonical,
        "include_memory",
        Some(if shapers.include_memory { "1" } else { "0" }),
    );
    append_cache_text(
        &mut canonical,
        "include_vcs",
        Some(if shapers.include_vcs { "1" } else { "0" }),
    );
    append_cache_text(
        &mut canonical,
        "output_format",
        shapers.output_format.as_deref(),
    );
    // The format the answer is presented in, which can differ from the one
    // the API was asked for (`minimal` with content asks the API for `full`).
    let presentation_format = input
        .output_format
        .as_deref()
        .map(|format| format.trim().to_ascii_lowercase());
    append_cache_text(
        &mut canonical,
        "presentation_format",
        presentation_format.as_deref(),
    );
    // Only an answer whose mode the tool chose says which mode it chose.
    let mode_left_to_tool = match input.mode.as_deref().map(str::trim) {
        Some(mode) => mode.is_empty() || mode.eq_ignore_ascii_case("auto"),
        None => true,
    };
    append_cache_text(
        &mut canonical,
        "mode_selection",
        Some(if mode_left_to_tool { "tool" } else { "caller" }),
    );
    // The compact and the complete answer of one search are two answers.
    append_cache_text(
        &mut canonical,
        "answer_shape",
        Some(if mode == SearchMode::Guided {
            "guided"
        } else if search_answer_is_strict(input) {
            "strict"
        } else {
            "complete"
        }),
    );
    append_cache_text(&mut canonical, "context_lines", context_lines.as_deref());
    append_cache_text(
        &mut canonical,
        "content_max_chars",
        Some(&content_max_chars),
    );
    append_cache_text(
        &mut canonical,
        "exact_match_boost_bits",
        exact_match_boost.as_deref(),
    );
    append_cache_text(
        &mut canonical,
        "hot_paths_identity",
        shapers.hot_paths_identity.as_deref(),
    );
    append_cache_field(
        &mut canonical,
        "query_vector_bits",
        input
            .query_vector
            .as_ref()
            .map(|_| framed_vector.as_slice()),
    );
    append_cache_text(
        &mut canonical,
        "index_freshness_ms",
        index_freshness.as_deref(),
    );
    append_cache_text(&mut canonical, "checkout_identity", checkout_identity);

    format!("search:v5:{}", sha256_hex_bytes(&canonical))
}

/// The key at a fixed link generation. The process's own count moves whenever
/// any test changes a link, and a key read on either side of that change
/// differs, so a test that compares two keys does not read it.
#[cfg(test)]
fn build_search_cache_key(
    workspace_id: Option<Uuid>,
    explicit_project_id: Option<Uuid>,
    input: &SearchInput,
    mode: SearchMode,
    resolved_guided_grounding_handle: Option<&str>,
    shapers: &ResolvedSearchCacheShapers,
    index_freshness: Option<chrono::DateTime<chrono::Utc>>,
    checkout_identity: Option<&str>,
) -> String {
    search_cache_key_at(
        workspace_id,
        explicit_project_id,
        input,
        mode,
        resolved_guided_grounding_handle,
        shapers,
        index_freshness,
        checkout_identity,
        "test-wire-tokenizer-namespace",
        0,
    )
}

fn caller_scoped_search_cache_key(base_key: &str, caller_identity: &str) -> String {
    let mut canonical = Vec::new();
    append_cache_text(&mut canonical, "base_key", Some(base_key));
    append_cache_text(&mut canonical, "caller_identity", Some(caller_identity));
    format!("search-caller:v2:{}", sha256_hex_bytes(&canonical))
}

// This policy file is normally gitignored, so git dirtiness cannot invalidate
// a rendered response when its rules change. Never replay one under new rules.
fn project_ignore_cache_fingerprint(folder_path: Option<&str>) -> Option<String> {
    let Some(folder_path) = folder_path else {
        return Some("no-local-checkout".to_string());
    };
    match std::fs::read(Path::new(folder_path).join(".contextstream/ignore")) {
        Ok(bytes) => Some(sha256_hex_bytes(&bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some("absent".to_string()),
        Err(_) => None,
    }
}

fn local_checkout_cache_identity(
    folder_path: Option<&str>,
    repository: Option<&str>,
    branch: Option<&str>,
    commit_sha: Option<&str>,
) -> Option<String> {
    let folder_path = folder_path?;
    let mut canonical = Vec::new();
    append_cache_text(&mut canonical, "folder_path", Some(folder_path));
    append_cache_text(&mut canonical, "repository", repository);
    append_cache_text(&mut canonical, "branch", branch);
    append_cache_text(&mut canonical, "commit_sha", commit_sha);
    Some(sha256_hex_bytes(&canonical))
}

fn effective_search_cache_project_id(
    explicit_project_id: Option<Uuid>,
    resolved_folder_project_id: Option<Uuid>,
    local_index_project_id: Option<Uuid>,
    resolved_project_id: Option<Uuid>,
) -> Option<Uuid> {
    explicit_project_id
        .or(resolved_folder_project_id)
        .or(local_index_project_id)
        .or(resolved_project_id)
}

/// Resolve a project for the optional pre-search drift ingest.
///
/// Content writes require machine-local evidence (a checkout-bound folder
/// mapping or the local index ledger), and every other active scope must agree
/// with it. Search itself may still surface a routing warning/fallback, but an
/// ambiguous read must never trigger file uploads or deletion deltas.
fn drift_ingest_project_id(
    explicit_project_id: Option<Uuid>,
    resolved_folder_project_id: Option<Uuid>,
    local_index_project_id: Option<Uuid>,
    session_project_id: Option<Uuid>,
) -> Option<Uuid> {
    let anchored = match (resolved_folder_project_id, local_index_project_id) {
        (Some(folder), Some(indexed)) if folder != indexed => return None,
        (Some(folder), _) => folder,
        (_, Some(indexed)) => indexed,
        (None, None) => return None,
    };
    if [explicit_project_id, session_project_id]
        .into_iter()
        .flatten()
        .any(|candidate| candidate != anchored)
    {
        return None;
    }
    Some(anchored)
}

/// Return the exact workspace authorized for a local content write.
///
/// Every automatic search-side ingest must prove the checkout-local
/// root/project/workspace binding and agreement with the active workspace.
/// The ingest POST carries this exact workspace as a required expected-scope
/// assertion; the server validates it atomically with the content mutation,
/// avoiding a raceable preflight GET on the first-answer path.
async fn validated_checkout_content_workspace(
    _client: &ContextStreamClient,
    folder_path: &str,
    workspace_id: Option<Uuid>,
    project_id: Uuid,
    operation: &'static str,
) -> Option<Uuid> {
    let Some(bound_workspace_id) =
        mcp_session::auto_init::checkout_binding_workspace(folder_path, project_id)
    else {
        tracing::warn!(
            operation,
            path_chars = folder_path.chars().count(),
            project_id = %project_id,
            "automatic search ingest skipped because the checkout binding is missing or invalid"
        );
        return None;
    };
    if workspace_id.is_some_and(|hinted| hinted != bound_workspace_id) {
        tracing::warn!(
            operation,
            path_chars = folder_path.chars().count(),
            project_id = %project_id,
            workspace_id = %bound_workspace_id,
            "automatic search ingest skipped because workspace scopes conflict"
        );
        return None;
    }
    Some(bound_workspace_id)
}

/// Whether a `search()` result may be served from / written to the per-process
/// result cache for this call.
///
/// Workspace-scoped (no folder) searches are always cacheable. Folder-scoped
/// searches — the developer-in-a-checkout case — are cacheable only when the
/// working tree is in sync with the index (`!folder_has_drift`, i.e. no tracked
/// files newer than the indexed snapshot), so an identical repeat query never
/// replays stale snippets after a local edit. Combined with keying the cache on
/// the index `indexed_at` (see `build_search_cache_key`), a re-ingest also
/// invalidates older entries. Previously folder-scoped searches bypassed the
/// cache entirely and re-paid the network round-trip on every identical call.
fn should_use_search_cache(session_folder_path: Option<&str>, folder_has_drift: bool) -> bool {
    match session_folder_path {
        None => true,
        Some(_) => !folder_has_drift,
    }
}

/// Record whether this call could use the result cache, and if not the first
/// reason it could not, for the call's telemetry stages. A hit overwrites
/// `cache` later.
fn record_search_cache_decision(
    use_search_cache: bool,
    has_caller_identity: bool,
    has_ignore_fingerprint: bool,
    checkout_scope_unroutable: bool,
    folder_has_drift: bool,
) {
    if use_search_cache {
        record_stage("cache", Value::from("miss"));
        return;
    }
    record_stage("cache", Value::from("bypass"));
    let reason = if !has_caller_identity {
        "no_caller_identity"
    } else if !has_ignore_fingerprint {
        "ignore_file_unreadable"
    } else if checkout_scope_unroutable {
        "checkout_unroutable"
    } else if folder_has_drift {
        "local_drift"
    } else {
        "other"
    };
    record_stage("cache_bypass", Value::from(reason));
}

/// Records how long it lived as a stage when dropped, so a stage cut short by
/// an early return or a cancel is still timed.
struct StageTimer {
    name: &'static str,
    started: Instant,
}

impl StageTimer {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            started: Instant::now(),
        }
    }
}

impl Drop for StageTimer {
    fn drop(&mut self) {
        record_stage_ms(self.name, self.started.elapsed());
    }
}

/// Wrap a hybrid call with HYBRID_FAST_FALLBACK; on timeout or 5xx-shaped
/// failure, fall back to semantic with a fresh budget so the caller still
/// gets a meaningful response set.
async fn hybrid_with_fast_fallback(
    client: &ContextStreamClient,
    params: SearchParams,
) -> Result<(SearchResponse, Option<String>)> {
    match tokio::time::timeout(
        HYBRID_FAST_FALLBACK,
        execute_api_search_attempt(client, SearchMode::Hybrid, params.clone()),
    )
    .await
    {
        Ok(Ok(attempt)) => Ok((attempt, None)),
        // A refused key refuses semantic too; say so at once (#386).
        Ok(Err(err)) if err.is_key_refusal() => Err(err),
        Ok(Err(err)) => {
            // Server-side error: try semantic so the caller isn't empty-handed.
            tracing::warn!(
                error = %err,
                "Hybrid search failed; falling back to semantic"
            );
            let attempt = execute_api_search_attempt(client, SearchMode::Semantic, params).await?;
            Ok((
                attempt,
                Some(
                    "Hybrid search returned an error; semantic results shown instead.".to_string(),
                ),
            ))
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = HYBRID_FAST_FALLBACK.as_secs(),
                "Hybrid search exceeded fast-fallback budget; falling back to semantic"
            );
            let attempt = execute_api_search_attempt(client, SearchMode::Semantic, params).await?;
            Ok((
                attempt,
                Some(format!(
                    "Hybrid search exceeded {}s; semantic results shown instead.",
                    HYBRID_FAST_FALLBACK.as_secs()
                )),
            ))
        }
    }
}

use crate::atlas_flags::{gate_decision, AtlasProductGate};
use crate::domains::scope::{is_project_scope_error, resolve_read_scope};
use crate::registry::ToolHandler;
use crate::schema::SchemaBuilder;

/// Maximum number of workspace projects to include when expanding team/cross-project fallback.
const TEAM_PROJECT_FALLBACK_LIMIT: usize = 12;

/// Maximum age for local dirty-file hints before they are ignored.
const DIRTY_FILE_RETENTION_HOURS: i64 = 12;

/// Cap dirty-file hints surfaced to the model to keep context compact.
const DIRTY_FILE_DISPLAY_LIMIT: usize = 12;

/// Maximum number of locally-changed files for which a drift-triggered
/// re-index runs synchronously (blocking the current search) so results
/// reflect the edits. Larger drift falls through to the background path.
const DRIFT_SYNC_MAX_FILES: usize = 10;
/// Raw local bytes synchronously read for drift repair before retrieval. This
/// keeps first-answer latency and memory bounded even when the changed files
/// themselves are large.
const DRIFT_SYNC_MAX_BYTES: usize = 1024 * 1024;
const DRIFT_BACKGROUND_BATCH_MAX_FILES: usize = 64;
const DRIFT_BACKGROUND_BATCH_MAX_BYTES: usize = 8 * 1024 * 1024;
const DRIFT_BACKGROUND_TOTAL_MAX_FILES: usize = 512;

/// Upper bound on how long a synchronous drift re-index may block the current
/// search before falling back to the background re-index + advisory path.
/// Upper bound for active-project preflight repair. The search path should wait
/// briefly for hotness, then continue with local enrichment and background
/// maintenance if the repair is still running.
const ACTIVE_INDEX_PREFLIGHT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(750);
const ACTIVE_INDEX_PREFLIGHT_MAX_FILES: usize = 20_000;
const ACTIVE_INDEX_IN_PROGRESS_GRACE_SECS: i64 = 15;
/// After the API refuses a search-triggered ingest (403/401), search stops
/// sending more for that checkout this long; it keeps answering from the
/// existing index. A 429 holds for its `Retry-After`, capped.
const ACTIVE_INDEX_REFUSED_HOLD: Duration = Duration::from_secs(10 * 60);
const ACTIVE_INDEX_RATE_LIMIT_FALLBACK: Duration = Duration::from_secs(120);
const ACTIVE_INDEX_HOLD_MAX: Duration = Duration::from_secs(30 * 60);
const HOT_PATH_HINT_LIMIT: usize = 8;
// v2 intentionally stops treating unvalidated search results as activity.
// Only live editor/dirty-file evidence may shape this advisory hint.
const HOT_PATH_PROFILE_VERSION: u32 = 2;
/// Graph enrichment is supplemental context for search results. Keep it on a
/// strict budget so a slow graph backend never blocks the primary search tool.
// Graph context is optional enrichment, never a prerequisite for returning
// ranked code evidence. Regional production showed unavailable graph calls
// consistently consuming the old 1.5s ceiling and dominating search P95.
// Keep a small warm-cache window, then return the core answer immediately.
const GRAPH_ENRICHMENT_TIMEOUT: Duration = Duration::from_millis(250);

const VCS_QUERY_SIGNALS: &[&str] = &[
    "pull request",
    "merge request",
    "pr #",
    "mr #",
    "issue #",
    "commit",
    "branch",
    "tag",
    "diff",
    "review",
    "merge",
    "rebase",
    "checkout",
    "push",
    "remote",
    "upstream",
    "downstream",
    "fork",
    "clone",
    "github",
    "gitlab",
    "bitbucket",
    "repo",
    "repository",
];

fn query_has_vcs_signal(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    VCS_QUERY_SIGNALS
        .iter()
        .any(|signal| lower.contains(signal))
}

fn extract_vcs_search_items(value: &serde_json::Value) -> Vec<serde_json::Value> {
    if let Some(arr) = value.as_array() {
        return arr.clone();
    }
    for key in &["data", "items", "results"] {
        if let Some(arr) = value.get(*key).and_then(|v| v.as_array()) {
            return arr.clone();
        }
    }
    Vec::new()
}

fn fetch_project_map_route_hint(
    client: &ContextStreamClient,
    project_id: Option<Uuid>,
    query: &str,
) -> Option<ProjectAgentMapRouteHint> {
    let project_id = project_id?;
    // Init prewarms this intelligence. A cold/missing map must never turn
    // best-effort routing into a synchronous search dependency.
    let response = client.cached_project_agent_map(project_id)?;

    if matches!(
        response.status.as_str(),
        "unavailable" | "building" | "failed"
    ) {
        return None;
    }

    response
        .route_hint
        .clone()
        .and_then(|route| filter_project_map_route_hint(route, query))
        .or_else(|| project_map_route_hint_from_structured(&response, query))
}

fn project_map_route_hint_from_structured(
    response: &ProjectAgentMapResponse,
    query: &str,
) -> Option<ProjectAgentMapRouteHint> {
    let routes = response
        .structured_json
        .get("search_routes")
        .and_then(Value::as_array)?;
    let query_tokens = project_map_route_query_tokens(query);
    if query_tokens.is_empty() {
        return None;
    }
    let mut best: Option<(usize, &Value)> = None;

    for route in routes {
        let mut route_text = Vec::new();
        if let Some(title) = route.get("title").and_then(Value::as_str) {
            route_text.push(title);
        }
        if let Some(paths) = route.get("paths").and_then(Value::as_array) {
            route_text.extend(paths.iter().filter_map(Value::as_str));
        }
        if let Some(suggested_queries) = route.get("suggested_queries").and_then(Value::as_array) {
            route_text.extend(suggested_queries.iter().filter_map(Value::as_str));
        }
        let weak_score = project_map_route_match_score(&query_tokens, route_text);
        let keyword_score = route
            .get("keywords")
            .and_then(Value::as_array)
            .map(|keywords| {
                keywords
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|keyword| {
                        let keyword_tokens = project_map_route_query_tokens(keyword);
                        !keyword_tokens.is_empty()
                            && keyword_tokens
                                .iter()
                                .all(|token| query_tokens.contains(token))
                    })
                    .count()
                    * 3
            })
            .unwrap_or_default();
        let score = weak_score + keyword_score;
        if score < project_map_route_min_match_score(query) {
            continue;
        }

        match best {
            Some((best_score, _)) if best_score >= score => {}
            _ => best = Some((score, route)),
        }
    }

    let (_score, route) = best?;
    let include_artifacts = query_explicitly_targets_artifacts(query);
    let paths = route
        .get("paths")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|path| include_artifacts || !is_artifact_like_path(path))
                .take(6)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if paths.is_empty() {
        return None;
    }

    Some(ProjectAgentMapRouteHint {
        title: route
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Project route")
            .to_string(),
        reason: "Matched query tokens against the prewarmed project map route index.".to_string(),
        paths,
        suggested_queries: route
            .get("suggested_queries")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .take(3)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        generated_at: response.generated_at.clone(),
        stale: response.stale,
    })
}

fn filter_project_map_route_hint(
    mut route: ProjectAgentMapRouteHint,
    query: &str,
) -> Option<ProjectAgentMapRouteHint> {
    if !query_explicitly_targets_artifacts(query) {
        route.paths.retain(|path| !is_artifact_like_path(path));
    }

    if route.paths.is_empty() {
        return None;
    }

    if !project_map_route_hint_matches_query(&route, query) {
        return None;
    }

    Some(route)
}

fn project_map_route_hint_matches_query(route: &ProjectAgentMapRouteHint, query: &str) -> bool {
    let tokens = project_map_route_query_tokens(query);
    if tokens.is_empty() {
        return false;
    }

    project_map_route_match_score(
        &tokens,
        std::iter::once(route.title.as_str())
            .chain(std::iter::once(route.reason.as_str()))
            .chain(route.paths.iter().map(String::as_str))
            .chain(route.suggested_queries.iter().map(String::as_str)),
    ) >= project_map_route_min_match_score(query)
}

/// Mirror the API project-map specificity floor. A single weak title/path
/// overlap is useful for a short lookup, but should not steer a multiword task
/// unless it has a real keyword match or several independent weak signals.
fn project_map_route_min_match_score(query: &str) -> usize {
    if query.split_whitespace().count() <= 2 {
        1
    } else {
        3
    }
}

fn project_map_route_match_score<'a, I>(tokens: &[String], texts: I) -> usize
where
    I: IntoIterator<Item = &'a str>,
{
    let mut haystack_tokens = texts
        .into_iter()
        .flat_map(local_snippet_query_tokens)
        .collect::<Vec<_>>();
    haystack_tokens.sort();
    haystack_tokens.dedup();

    tokens.iter().fold(0usize, |score, token| {
        if haystack_tokens.binary_search(token).is_ok() {
            score
                + if token.contains('_') || token.contains('/') || token.len() >= 5 {
                    2
                } else {
                    1
                }
        } else {
            score
        }
    })
}

fn project_map_route_query_tokens(query: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "and", "app", "code", "file", "files", "find", "for", "from", "how", "into", "lib",
        "project", "query", "route", "search", "src", "that", "the", "this", "what", "where",
        "why", "with",
    ];

    local_snippet_query_tokens(query)
        .into_iter()
        .filter(|token| {
            (token.len() >= 3 || token.contains('_') || token.contains('/'))
                && !STOPWORDS.contains(&token.as_str())
        })
        .collect()
}

fn should_fetch_project_map_route_hint(
    query: &str,
    output_format: Option<&str>,
    result: &SearchResponse,
) -> bool {
    if output_format.is_some_and(|format| format.eq_ignore_ascii_case("count"))
        || result.results.is_empty()
        || is_identifier_query(query)
        || looks_like_symbol_anchor_query(query)
    {
        return false;
    }

    // A map route is useful for a substantive task/concept query. Tiny
    // lookups almost never match a route and should not pay the map assembly
    // cost just to return `None`.
    project_map_route_query_tokens(query).len() >= 2
}

fn should_fetch_graph_enrichment(query: &str, count_only_output: bool, no_hits: bool) -> bool {
    !count_only_output
        && !no_hits
        && !is_identifier_query(query)
        && !looks_like_symbol_anchor_query(query)
}

fn format_project_map_route_hint(route: &ProjectAgentMapRouteHint) -> String {
    let mut text = format!(
        "[PROJECT_MAP_ROUTE] {}{}.\n",
        route.title,
        if route.stale && is_debug_enabled() {
            " (stale)"
        } else {
            ""
        }
    );
    if !route.paths.is_empty() {
        text.push_str(&format!(
            "Start with: {}.\n",
            route
                .paths
                .iter()
                .take(6)
                .map(|path| format!("`{}`", path))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !route.suggested_queries.is_empty() {
        text.push_str(&format!(
            "Suggested query: `{}`.\n",
            route.suggested_queries[0]
        ));
    }
    text
}

fn concise_tool_text_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match std::env::var("CONTEXTSTREAM_CONCISE_TOOL_TEXT") {
        Ok(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        // Default ON so users don't get flooded with tool chatter.
        Err(_) => true,
    })
}

fn build_hot_paths_hint(query: &str, active_paths: &[String]) -> Option<HotPathsHint> {
    // Search results are hypotheses, not user activity. Feeding them back into
    // the next request created a self-reinforcing ranking loop and changed the
    // cache key after every call. Use only current editor/dirty-file evidence.
    let mut merged: HashMap<String, (f64, String)> = HashMap::new();
    for path in active_paths {
        let normalized = path.trim().replace('\\', "/");
        if normalized.is_empty() {
            continue;
        }
        merged
            .entry(normalized)
            .or_insert((0.9, "active".to_string()));
    }

    let mut entries: Vec<HotPathHintEntry> = merged
        .into_iter()
        .map(|(path, (score, source))| HotPathHintEntry {
            path,
            score,
            source,
        })
        .collect();
    entries.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.source.cmp(&b.source))
    });
    entries.truncate(HOT_PATH_HINT_LIMIT);
    if entries.is_empty() {
        return None;
    }

    let broad_query = {
        let trimmed = query.trim();
        trimmed.len() <= 2 || trimmed.split_whitespace().count() > 14
    };
    let raw_confidence =
        entries.iter().map(|entry| entry.score).sum::<f64>() / (HOT_PATH_HINT_LIMIT as f64);
    let confidence = raw_confidence.clamp(0.0, 1.0) * if broad_query { 0.55 } else { 1.0 };

    Some(HotPathsHint {
        entries,
        confidence,
        generated_at: chrono::Utc::now().to_rfc3339(),
        profile_version: HOT_PATH_PROFILE_VERSION,
    })
}

/// Search mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchMode {
    /// Explore returned an answer without naming its concrete mode.
    Auto,
    #[default]
    Hybrid,
    Semantic,
    Keyword,
    Pattern,
    Exhaustive,
    Refactor,
    Team,
    Crawl,
    /// One-call agent navigation: bounded code/memory retrieval plus optional
    /// fast-model guidance, always returned alongside raw evidence.
    Guided,
    /// Legacy fuzzy / typo-tolerant mode. It is explicit-only and never
    /// auto-selected. When no compatibility provider is available, the request
    /// falls through to keyword search with a degradation note.
    Fuzzy,
    /// Legacy vector-search mode. It accepts a caller-supplied `query_vector`.
    /// Metadata
    /// filters are parsed out of the query string — `branch:main`,
    /// `lang:rust`, `recent:7d`, `project:<uuid>`, `path:src/…`.
    Vector,
}

impl SearchMode {
    pub fn from_str(s: &str) -> Self {
        Self::parse(s).unwrap_or(Self::Hybrid)
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s.to_lowercase().as_str() {
            "hybrid" => Self::Hybrid,
            "semantic" => Self::Semantic,
            "keyword" | "text" => Self::Keyword,
            "pattern" | "regex" => Self::Pattern,
            "exhaustive" => Self::Exhaustive,
            "refactor" => Self::Refactor,
            "team" => Self::Team,
            "crawl" | "deep" => Self::Crawl,
            "guided" | "navigate" => Self::Guided,
            "fuzzy" | "typo" => Self::Fuzzy,
            "vector" | "knn" => Self::Vector,
            _ => return None,
        })
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Hybrid => "hybrid",
            Self::Semantic => "semantic",
            Self::Keyword => "keyword",
            Self::Pattern => "pattern",
            Self::Exhaustive => "exhaustive",
            Self::Refactor => "refactor",
            Self::Team => "team",
            Self::Crawl => "crawl",
            Self::Guided => "guided",
            Self::Fuzzy => "fuzzy",
            Self::Vector => "vector",
        }
    }
}

/// Prefixes that indicate a count query.
const COUNT_QUERY_PREFIXES: &[&str] = &["how many ", "count ", "count of ", "number of ", "total "];

/// Phrases that indicate all-occurrences intent.
const ALL_MATCH_KEYWORDS: &[&str] = &[
    "all occurrences",
    "all matches",
    "find all",
    "every usage",
    "every occurrence",
    "all usages",
];

/// Phrases that indicate team search intent.
const TEAM_QUERY_KEYWORDS: &[&str] = &[
    "team-wide",
    "teamwide",
    "cross-project",
    "cross project",
    "across projects",
    "all workspaces",
    "all projects",
];

/// Terms that usually indicate a docs lookup request (not codebase search).
const DOC_QUERY_KEYWORDS: &[&str] = &[
    "doc",
    "docs",
    "document",
    "documents",
    "spec",
    "specification",
    "plan",
    "roadmap",
];

/// Verbs that usually indicate listing/finding docs.
const DOC_LOOKUP_VERBS: &[&str] = &[
    "list", "show", "find", "open", "read", "lookup", "look up", "get",
];

/// Leading words that typically indicate semantic/natural-language search.
const QUESTION_WORDS: &[&str] = &[
    "how", "what", "where", "why", "when", "which", "who", "does", "is", "can", "should",
];

/// Common natural-language words that should not be treated as symbol anchors.
const SYMBOL_ANCHOR_STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "where", "which", "what", "when",
    "does", "how", "bug", "fixed", "tests", "test", "code", "file",
];

/// Path fragments that usually indicate generated/docs/build artifacts.
const SYMBOL_NOISE_PATH_TERMS: &[&str] = &[
    "/openapi/",
    "/essentials/",
    "/generated/",
    "/gen/",
    "/dist/",
    "/build/",
    "/target/",
    "/node_modules/",
    "/coverage/",
    "/vendor/",
    "/docs/",
    "/.next/",
    "/.next.bak",
];

/// Top-score threshold under which hybrid results are considered weak for NL queries.
const HYBRID_LOW_CONFIDENCE_SCORE: f64 = 0.55;

/// Minimum top-score improvement required to prefer semantic fallback over hybrid.
const SEMANTIC_SWITCH_MIN_IMPROVEMENT: f64 = 0.02;

/// Hard cap for mode-escalation retries performed after initial search.
const MAX_MODE_ESCALATION_ATTEMPTS: usize = 2;

/// Default hard character budget for rendered search text output.
///
/// High-volume modes (exhaustive can return up to 300 server-side rows) must
/// never blow past harness tool-result token caps — Claude Code, for example,
/// rejects oversized tool results, dumps them to a file, and derails the agent
/// into a subagent-read loop. Observed failure: one auto-escalated exhaustive
/// call rendered 271 rows / 61,739 chars.
const SEARCH_TEXT_OUTPUT_BUDGET_DEFAULT: usize = 24_000;
const SEARCH_STRUCTURED_OUTPUT_BUDGET_DEFAULT: usize = 24_000;
/// Final serialized `ToolResult` envelope for search. This is deliberately a
/// byte proxy, not a tokenizer claim: the exact model transport/tokenizer is
/// still enforced by the staged tokenizer work. The proxy nevertheless stops
/// text + duplicated structured content from jointly escaping their budgets.
const SEARCH_TOOL_RESULT_WIRE_BUDGET_DEFAULT: usize = 32_000;
/// The minimum must carry the largest backend-minted rf2 cursor (5,654 bytes)
/// plus mandatory trust/scope controls and a small actionable text envelope.
const SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN: usize = 12_000;
const SEARCH_TOOL_RESULT_WIRE_BUDGET_MAX: usize = 96_000;
const SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN: usize = 10_000;
/// Exact maximum emitted by the backend's compact rf2 producer: a 4,204-byte
/// binary payload (including a 4,096-byte keyset path) becomes 5,606 bytes of
/// unpadded base64url, plus `rf2.`, a separator, and a 43-byte HMAC signature.
/// Keep aligned with ContextStream API `REFACTOR_CURSOR_MAX_BYTES` and its
/// producer/request boundary test.
const MAX_VALID_SEARCH_CURSOR_BYTES: usize = 5_654;

/// Resolve the rendered-text budget, overridable via
/// `CONTEXTSTREAM_SEARCH_MAX_OUTPUT_CHARS` (clamped to 4_000..=200_000).
fn search_text_output_budget() -> usize {
    std::env::var("CONTEXTSTREAM_SEARCH_MAX_OUTPUT_CHARS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| value.clamp(4_000, 200_000))
        .unwrap_or(SEARCH_TEXT_OUTPUT_BUDGET_DEFAULT)
}

/// The room the text's rows and paths really have: the text budget, and no
/// more than what the whole answer's size limit leaves beside the structured
/// half at its cap and a reserve for the notices and sections that follow
/// the rows and for the text's JSON escaping. Within it the text's own cut
/// fires (with its header and offset) and the final size cut never has to
/// cut text.
/// The room the rows of an answer that goes out as its text alone have: the
/// whole answer's size limit but a reserve for the notices, since no
/// structured half goes beside it (and never less than the text budget).
fn search_text_alone_row_budget() -> usize {
    const TEXT_ENVELOPE_RESERVE: usize = 3_000;
    search_tool_result_wire_budget()
        .saturating_sub(TEXT_ENVELOPE_RESERVE)
        .max(search_text_row_budget())
}

fn search_text_row_budget() -> usize {
    const TEXT_ENVELOPE_RESERVE: usize = 3_000;
    let wire = search_tool_result_wire_budget();
    let structured_cap =
        search_structured_output_budget().min((wire / 2).max(SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN));
    search_text_output_budget()
        .min(
            wire.saturating_sub(structured_cap)
                .saturating_sub(TEXT_ENVELOPE_RESERVE),
        )
        .max(2_000)
}

/// Structured content is billed to the same agent context window as text, so
/// it needs its own hard envelope. Keep the default aligned with rendered text
/// while capping the override below the historical 200k harness ceiling.
fn search_structured_output_budget() -> usize {
    std::env::var("CONTEXTSTREAM_SEARCH_MAX_STRUCTURED_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| value.clamp(SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN, 64_000))
        .unwrap_or(SEARCH_STRUCTURED_OUTPUT_BUDGET_DEFAULT)
}

fn search_tool_result_wire_budget() -> usize {
    std::env::var("CONTEXTSTREAM_SEARCH_MAX_WIRE_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|value| {
            value.clamp(
                SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN,
                SEARCH_TOOL_RESULT_WIRE_BUDGET_MAX,
            )
        })
        .unwrap_or(SEARCH_TOOL_RESULT_WIRE_BUDGET_DEFAULT)
}

/// Count the exact JSON bytes without materializing a second serialized copy.
/// When a limit is supplied, serialization stops as soon as the limit is
/// crossed; this keeps adversarial multi-megabyte diagnostics from being
/// traversed repeatedly merely to learn that they do not fit.
struct CappedCountingWriter {
    bytes: usize,
    limit: usize,
    exceeded: bool,
}

impl CappedCountingWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: 0,
            limit,
            exceeded: false,
        }
    }
}

impl Write for CappedCountingWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.len() > self.limit.saturating_sub(self.bytes) {
            self.bytes = self.limit.saturating_add(1);
            self.exceeded = true;
            return Err(io::Error::other(
                "serialized search payload exceeded byte cap",
            ));
        }
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct SerializedSize {
    bytes: usize,
    is_lower_bound: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct SerializationBudgetStats {
    attempts: usize,
    early_aborts: usize,
}

fn serialized_size_up_to<T: Serialize>(value: &T, limit: usize) -> SerializedSize {
    let mut writer = CappedCountingWriter::new(limit);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => SerializedSize {
            bytes: writer.bytes,
            is_lower_bound: false,
        },
        Err(_) if writer.exceeded => SerializedSize {
            bytes: limit.saturating_add(1),
            is_lower_bound: true,
        },
        Err(_) => SerializedSize {
            bytes: usize::MAX,
            is_lower_bound: false,
        },
    }
}

fn serialized_json_bytes(value: &Value) -> usize {
    serialized_size_up_to(value, usize::MAX).bytes
}

fn serialized_json_bytes_counted(value: &Value, stats: &mut SerializationBudgetStats) -> usize {
    stats.attempts = stats.attempts.saturating_add(1);
    serialized_json_bytes(value)
}

fn serialized_json_size_capped_counted(
    value: &Value,
    limit: usize,
    stats: &mut SerializationBudgetStats,
) -> SerializedSize {
    stats.attempts = stats.attempts.saturating_add(1);
    let size = serialized_size_up_to(value, limit);
    if size.is_lower_bound {
        stats.early_aborts = stats.early_aborts.saturating_add(1);
    }
    size
}

fn truncate_json_string(value: &str, max_chars: usize) -> String {
    let Some((byte_index, _)) = value.char_indices().nth(max_chars) else {
        return value.to_string();
    };
    let mut truncated = value[..byte_index].to_string();
    truncated.push('…');
    truncated
}

fn bounded_scalar(value: &Value, max_string_chars: usize) -> Option<Value> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => Some(value.clone()),
        Value::String(text) => Some(Value::String(truncate_json_string(text, max_string_chars))),
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn compact_object_fields(
    value: &Value,
    fields: &[(&str, usize)],
) -> Option<serde_json::Map<String, Value>> {
    let source = value.as_object()?;
    let compact = fields
        .iter()
        .filter_map(|(field, max_chars)| {
            source
                .get(*field)
                .and_then(|value| bounded_scalar(value, *max_chars))
                .map(|value| ((*field).to_string(), value))
        })
        .collect::<serde_json::Map<_, _>>();
    (!compact.is_empty()).then_some(compact)
}

/// Trust and scope controls must survive hard compaction, but upstream prose
/// and arbitrary object keys must not be able to make those controls
/// unbounded. Keep only the fixed contract fields agents need to decide
/// whether the evidence is usable.
fn compact_fixed_control(field: &str, value: &Value) -> Value {
    match field {
        "index_trust" => {
            const ROOT: &[(&str, usize)] = &[
                ("project_id", 64),
                ("repository", 256),
                ("committed_generation", 32),
                ("indexed_at", 64),
                ("source_machine", 128),
                ("source_branch", 128),
                ("source_commit_sha", 128),
                ("result_generation_coverage_complete", 8),
                ("result_generation_consistent", 8),
            ];
            const LOCAL: &[(&str, usize)] = &[
                ("project_id", 64),
                ("repository", 256),
                ("branch", 128),
                ("commit_sha", 128),
                ("worktree_dirty", 8),
                ("drift", 8),
            ];
            const CHECKS: &[(&str, usize)] = &[
                ("resolved_project_match", 8),
                ("local_project_match", 8),
                ("repository_match", 8),
                ("branch_match", 8),
                ("commit_match", 8),
                ("generation_consistent", 8),
            ];
            let mut compact = compact_object_fields(value, ROOT).unwrap_or_default();
            if let Some(local) = value
                .get("local")
                .and_then(|value| compact_object_fields(value, LOCAL))
            {
                compact.insert("local".to_string(), Value::Object(local));
            }
            if let Some(checks) = value
                .get("checks")
                .and_then(|value| compact_object_fields(value, CHECKS))
            {
                compact.insert("checks".to_string(), Value::Object(checks));
            }
            Value::Object(compact)
        }
        "scope_reliability" => {
            const ROOT: &[(&str, usize)] = &[
                ("usable", 8),
                ("scope_match", 8),
                ("scope_invalid", 8),
                ("reason", 128),
            ];
            const REPAIR: &[(&str, usize)] = &[("attempted", 8), ("succeeded", 8), ("reason", 160)];
            let mut compact = compact_object_fields(value, ROOT).unwrap_or_default();
            if let Some(repair) = value
                .get("repair")
                .and_then(|value| compact_object_fields(value, REPAIR))
            {
                compact.insert("repair".to_string(), Value::Object(repair));
            }
            Value::Object(compact)
        }
        "scope_diagnostics" => {
            const FIELDS: &[(&str, usize)] = &[
                ("scope_valid", 8),
                ("scope_reason", 160),
                ("fallback_used", 8),
                ("fallback_reason", 160),
                ("project_index_state", 64),
                ("remediation_attempted", 8),
                ("remediation_note", 240),
            ];
            Value::Object(compact_object_fields(value, FIELDS).unwrap_or_default())
        }
        "index_health" => {
            const FIELDS: &[(&str, usize)] = &[
                ("freshness", 32),
                ("confidence", 32),
                ("age_hours", 32),
                ("scope_match", 8),
                ("drift_detected", 8),
                ("changed_file_count", 32),
                ("indexed_at", 64),
                ("recommendation", 240),
            ];
            Value::Object(compact_object_fields(value, FIELDS).unwrap_or_default())
        }
        _ => bounded_scalar(value, 512).unwrap_or(Value::Null),
    }
}

fn compact_essential_control(field: &str, value: &Value) -> Value {
    match field {
        "index_trust" => {
            const ROOT: &[(&str, usize)] = &[
                ("project_id", 64),
                ("committed_generation", 32),
                ("result_generation_coverage_complete", 8),
                ("result_generation_consistent", 8),
            ];
            const CHECKS: &[(&str, usize)] = &[
                ("resolved_project_match", 8),
                ("local_project_match", 8),
                ("repository_match", 8),
                ("branch_match", 8),
                ("commit_match", 8),
                ("generation_consistent", 8),
            ];
            let mut compact = compact_object_fields(value, ROOT).unwrap_or_default();
            if let Some(checks) = value
                .get("checks")
                .and_then(|value| compact_object_fields(value, CHECKS))
            {
                compact.insert("checks".to_string(), Value::Object(checks));
            }
            Value::Object(compact)
        }
        "scope_reliability" => compact_fixed_control(field, value),
        "scope_diagnostics" => {
            const FIELDS: &[(&str, usize)] = &[
                ("scope_valid", 8),
                ("fallback_used", 8),
                ("project_index_state", 64),
                ("remediation_attempted", 8),
            ];
            Value::Object(compact_object_fields(value, FIELDS).unwrap_or_default())
        }
        _ => compact_fixed_control(field, value),
    }
}

fn search_cursor_protocol_violation(cursor: &str) -> Option<&'static str> {
    if cursor.len() > MAX_VALID_SEARCH_CURSOR_BYTES {
        return Some("cursor_exceeds_max_bytes");
    }
    // Opaque cursors are transport tokens, not free-form prose. Reject JSON
    // escape-amplifying/control characters so the declared byte maximum also
    // bounds their serialized representation. Backend-minted signed `rf1` and
    // `rf2` base64url tokens remain valid.
    cursor
        .chars()
        .any(|character| character.is_control() || matches!(character, '"' | '\\'))
        .then_some("cursor_contains_invalid_transport_characters")
}

fn sanitize_search_continuation(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let violation = match object.get("next_cursor") {
        Some(Value::String(cursor)) => {
            search_cursor_protocol_violation(cursor).map(|reason| (reason, cursor.len()))
        }
        Some(_) => Some(("cursor_must_be_a_string", 0)),
        None => None,
    };
    if let Some((reason, cursor_bytes)) = violation {
        object.remove("next_cursor");
        object.insert("continuation_unavailable".to_string(), Value::Bool(true));
        object.insert(
            "continuation_protocol_violation".to_string(),
            Value::String(reason.to_string()),
        );
        object.insert(
            "continuation_cursor_bytes".to_string(),
            serde_json::json!(cursor_bytes),
        );
        object.insert(
            "max_valid_cursor_bytes".to_string(),
            serde_json::json!(MAX_VALID_SEARCH_CURSOR_BYTES),
        );
    }
}

fn compact_json_diagnostic(value: &Value, depth: usize) -> Value {
    if depth >= 4 {
        return match value {
            Value::String(text) => Value::String(truncate_json_string(text, 240)),
            Value::Array(items) => serde_json::json!({ "item_count": items.len() }),
            Value::Object(object) => serde_json::json!({ "field_count": object.len() }),
            _ => value.clone(),
        };
    }
    match value {
        Value::String(text) => Value::String(truncate_json_string(text, 600)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(20)
                .map(|item| compact_json_diagnostic(item, depth + 1))
                .collect(),
        ),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .take(32)
                .map(|(key, value)| {
                    (
                        truncate_json_string(key, 128),
                        compact_json_diagnostic(value, depth + 1),
                    )
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}

/// Hybrid code search collapses identical chunks found at different paths into
/// one result and lists the copies in its metadata: `duplicate_count` (other
/// distinct locations of the same chunk) and `duplicate_locations` (up to 20
/// `{file_path, start_line, end_line}` objects, plus `project_id` when it
/// differs). Uncompacted output passes both through unchanged.
///
/// Under the structured budget `duplicate_count` is kept as is and
/// `duplicate_locations` becomes at most this many `"path:start-end"` strings
/// (` (project <id>)` appended for another project), followed by `"+N more"`
/// when `duplicate_count` exceeds the entries shown. The compacted response
/// says so in `structured_budget.duplicate_locations`.
const COMPACT_DUPLICATE_LOCATIONS_MAX: usize = 5;
const COMPACT_DUPLICATE_LOCATIONS_DOC: &str =
    "compact: up to 5 \"path:start-end\" strings, then \"+N more\"";
/// Copies named in the text rendering of one result.
const TEXT_DUPLICATE_LOCATIONS_MAX: usize = 3;
const DUPLICATE_LOCATION_PATH_MAX_CHARS: usize = 256;

/// The copies of a collapsed result, read from its `metadata`.
struct DuplicateLocations {
    /// Other locations holding the identical chunk: `duplicate_count`, or the
    /// number listed when the count is missing or smaller.
    count: usize,
    /// Every listed location as `path:start-end`, in rank order.
    labels: Vec<String>,
    /// Every listed location is a distinct file other than the result's own,
    /// so the copies can be called files rather than locations.
    distinct_files: bool,
}

fn duplicate_location_label(entry: &Value) -> Option<String> {
    let object = match entry {
        Value::String(text) => {
            let text = text.trim();
            return (!text.is_empty())
                .then(|| truncate_json_string(text, DUPLICATE_LOCATION_PATH_MAX_CHARS));
        }
        Value::Object(object) => object,
        _ => return None,
    };
    let path = object
        .get("file_path")
        .or_else(|| object.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    let mut label = truncate_json_string(path, DUPLICATE_LOCATION_PATH_MAX_CHARS);
    let line = |field: &str| {
        object
            .get(field)
            .and_then(Value::as_u64)
            .filter(|line| *line > 0)
    };
    match (line("start_line"), line("end_line")) {
        (Some(start), Some(end)) if end > start => label.push_str(&format!(":{start}-{end}")),
        (Some(start), _) => label.push_str(&format!(":{start}")),
        _ => {}
    }
    if let Some(project_id) = object
        .get("project_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|project_id| !project_id.is_empty())
    {
        label.push_str(&format!(
            " (project {})",
            truncate_json_string(project_id, 64)
        ));
    }
    Some(label)
}

fn duplicate_location_file_key(entry: &Value) -> Option<(String, String)> {
    let normalize = |path: &str| path.trim().replace('\\', "/");
    match entry {
        Value::String(text) => Some((String::new(), normalize(text))),
        Value::Object(object) => {
            let path = object
                .get("file_path")
                .or_else(|| object.get("path"))
                .and_then(Value::as_str)?;
            let project_id = object
                .get("project_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            Some((project_id, normalize(path)))
        }
        _ => None,
    }
}

fn duplicate_locations_from_metadata(
    metadata: &serde_json::Map<String, Value>,
    own_path: Option<&str>,
) -> Option<DuplicateLocations> {
    let entries = metadata
        .get("duplicate_locations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let labels: Vec<String> = entries
        .iter()
        .filter_map(duplicate_location_label)
        .collect();
    let declared = metadata
        .get("duplicate_count")
        .and_then(Value::as_u64)
        .map(|count| usize::try_from(count).unwrap_or(usize::MAX))
        .unwrap_or_default();
    let count = declared.max(labels.len());
    if count == 0 {
        return None;
    }
    // The result's own path may already be rooted at the session's checkout
    // (`resolve_search_paths`) while the API lists copies repo-relative.
    let own_path = own_path
        .map(|path| path.trim().replace('\\', "/"))
        .filter(|path| !path.is_empty());
    let is_own_file = |(project_id, path): &(String, String)| {
        project_id.is_empty()
            && own_path.as_deref().is_some_and(|own| {
                own == path || own.ends_with(&format!("/{}", path.trim_start_matches('/')))
            })
    };
    let mut seen = HashSet::new();
    let distinct_files = !labels.is_empty()
        && entries.iter().all(|entry| {
            duplicate_location_file_key(entry)
                .is_some_and(|key| !is_own_file(&key) && seen.insert(key))
        });
    Some(DuplicateLocations {
        count,
        labels,
        distinct_files,
    })
}

fn result_duplicate_locations(item: &mcp_types::api::SearchResult) -> Option<DuplicateLocations> {
    duplicate_locations_from_metadata(
        item.metadata.as_ref()?.as_object()?,
        item.file_path.as_deref(),
    )
}

fn compact_duplicate_locations_value(duplicates: &DuplicateLocations) -> Value {
    let mut entries: Vec<Value> = duplicates
        .labels
        .iter()
        .take(COMPACT_DUPLICATE_LOCATIONS_MAX)
        .cloned()
        .map(Value::String)
        .collect();
    let more = duplicates.count.saturating_sub(entries.len());
    if more > 0 {
        entries.push(Value::String(format!("+{more} more")));
    }
    Value::Array(entries)
}

/// One indented text line naming a collapsed result's copies, e.g.
/// `identical chunk also in 5 other files: a.py:1-9, b.py:1-9, c.py:1-9, +2 more`.
fn duplicate_locations_text_line(
    item: &mcp_types::api::SearchResult,
    list_locations: bool,
) -> Option<String> {
    let duplicates = result_duplicate_locations(item)?;
    let noun = match (duplicates.distinct_files, duplicates.count == 1) {
        (true, true) => "other file",
        (true, false) => "other files",
        (false, true) => "other location",
        (false, false) => "other locations",
    };
    let mut line = format!("   identical chunk also in {} {}", duplicates.count, noun);
    if list_locations && !duplicates.labels.is_empty() {
        let shown: Vec<&str> = duplicates
            .labels
            .iter()
            .take(TEXT_DUPLICATE_LOCATIONS_MAX)
            .map(String::as_str)
            .collect();
        line.push_str(": ");
        line.push_str(&shown.join(", "));
        let more = duplicates.count.saturating_sub(shown.len());
        if more > 0 {
            line.push_str(&format!(", +{more} more"));
        }
    }
    line.push('\n');
    Some(line)
}

fn compact_search_result_value(value: &Value) -> Value {
    let Some(source) = value.as_object() else {
        return compact_json_diagnostic(value, 0);
    };
    const EVIDENCE_FIELDS: &[&str] = &[
        "id",
        "title",
        "file_path",
        "path",
        "start_line",
        "end_line",
        "language",
        "location",
        "breadcrumb",
        "score",
        "origin",
        "source_type",
        "content",
        "snippet",
        "text",
        // Whose project the row is from, that the server did not check it,
        // and that the tool found it itself: a row is dropped before these
        // are.
        "project_id",
        "unverified",
        "source",
        // The row's place in the API's page, until the cut has run.
        API_ROW_KEY,
    ];
    const METADATA_FIELDS: &[&str] = &[
        API_ROW_KEY,
        "start_line",
        "end_line",
        "symbol",
        "snippet",
        "content_hash",
        "path",
        "duplicate_count",
        // What the server checked of the row.
        "literal_match",
        "literal_verified",
        "content_start_line",
        "exact_search_only",
    ];

    let mut compact = serde_json::Map::new();
    for field in EVIDENCE_FIELDS {
        if let Some(value) = source.get(*field) {
            let value = match (*field, value) {
                ("content" | "snippet" | "text", Value::String(text)) => {
                    Value::String(truncate_json_string(text, 700))
                }
                ("title" | "breadcrumb", Value::String(text)) => {
                    Value::String(truncate_json_string(text, 240))
                }
                (
                    "id" | "file_path" | "path" | "location" | "language" | "origin"
                    | "source_type",
                    Value::String(text),
                ) => Value::String(truncate_json_string(text, 512)),
                _ => bounded_scalar(value, 128).unwrap_or(Value::Null),
            };
            compact.insert((*field).to_string(), value);
        }
    }
    if let Some(metadata) = source.get("metadata").and_then(Value::as_object) {
        let mut selected: serde_json::Map<String, Value> = METADATA_FIELDS
            .iter()
            .filter_map(|field| {
                metadata.get(*field).map(|value| {
                    let max_chars = if matches!(*field, "snippet") {
                        700
                    } else {
                        512
                    };
                    let value = bounded_scalar(value, max_chars).unwrap_or(Value::Null);
                    ((*field).to_string(), value)
                })
            })
            .collect();
        if metadata.contains_key("duplicate_locations") {
            let own_path = source.get("file_path").and_then(Value::as_str);
            if let Some(duplicates) = duplicate_locations_from_metadata(metadata, own_path) {
                selected.insert(
                    "duplicate_locations".to_string(),
                    compact_duplicate_locations_value(&duplicates),
                );
            }
        }
        if !selected.is_empty() {
            compact.insert("metadata".to_string(), Value::Object(selected));
        }
    }
    Value::Object(compact)
}

fn hard_search_result_value(value: &Value) -> Value {
    let Some(source) = value.as_object() else {
        return Value::Object(serde_json::Map::new());
    };
    const STRING_FIELDS: &[(&str, usize)] = &[
        ("id", 256),
        ("title", 240),
        ("file_path", 512),
        ("path", 512),
        ("language", 64),
        ("location", 512),
        ("breadcrumb", 240),
        ("origin", 64),
        ("source_type", 64),
        ("project_id", 64),
        ("source", 64),
    ];
    const SCALAR_FIELDS: &[&str] = &["start_line", "end_line", "score", "unverified", API_ROW_KEY];
    let mut compact = serde_json::Map::new();
    for (field, max_chars) in STRING_FIELDS {
        if let Some(Value::String(text)) = source.get(*field) {
            compact.insert(
                (*field).to_string(),
                Value::String(truncate_json_string(text, *max_chars)),
            );
        }
    }
    for field in SCALAR_FIELDS {
        if let Some(value) = source
            .get(*field)
            .and_then(|value| bounded_scalar(value, 0))
        {
            compact.insert((*field).to_string(), value);
        }
    }
    // What the server checked of the row stays with it at every level.
    let checked: serde_json::Map<String, Value> = ["literal_match", "literal_verified"]
        .iter()
        .filter_map(|field| {
            let value = source.get("metadata")?.get(*field)?;
            Some(((*field).to_string(), bounded_scalar(value, 32)?))
        })
        .collect();
    if !checked.is_empty() {
        compact.insert("metadata".to_string(), Value::Object(checked));
    }
    Value::Object(compact)
}

/// The paths a deeper level of the structured size cut keeps, and the
/// entries of a caveat list (path notes, linked workspaces) beside them.
const COMPACT_PATHS_KEPT: usize = 20;

/// The caveats of a compact answer, bounded: what says how far the rows can
/// be trusted is kept at every level of the size budget, with each string
/// cut to `max_chars` (the cut is marked). A row is dropped before a caveat
/// is.
fn bounded_caveats(source: &Value, max_chars: usize) -> serde_json::Map<String, Value> {
    const CAVEATS: &[&str] = &[
        "literal_match",
        "paths_note",
        "count_note",
        "page_note",
        "timeout_note",
        "searched_also",
        "linked_workspaces",
        "related_projects_skipped",
        "checkout_note",
        "mode_note",
        "query_note",
        "confidence",
        "local_changes",
        "path_notes",
        "project_index_state",
        "scope_reason",
        "scope_widened",
    ];
    fn bounded(value: &Value, max_chars: usize, depth: usize) -> Value {
        match value {
            Value::String(text) => Value::String(truncate_json_string(text, max_chars)),
            // As many entries as the paths level keeps paths, so every
            // kept path keeps its note.
            Value::Array(items) if depth < 3 => Value::Array(
                items
                    .iter()
                    .take(COMPACT_PATHS_KEPT)
                    .map(|item| bounded(item, max_chars, depth + 1))
                    .collect(),
            ),
            Value::Object(object) if depth < 3 => Value::Object(
                object
                    .iter()
                    .take(12)
                    .map(|(key, item)| {
                        (
                            truncate_json_string(key, 64),
                            bounded(item, max_chars, depth + 1),
                        )
                    })
                    .collect(),
            ),
            Value::Array(_) | Value::Object(_) => Value::Null,
            scalar => scalar.clone(),
        }
    }
    CAVEATS
        .iter()
        .filter_map(|key| {
            let value = source.get(*key).filter(|value| !value.is_null())?;
            Some(((*key).to_string(), bounded(value, max_chars, 0)))
        })
        .collect()
}

fn insert_structured_budget_report(
    value: &mut Value,
    byte_limit: usize,
    bytes_before: SerializedSize,
    original_results: usize,
) {
    let kept_results = value
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or_default();
    if let Some(object) = value.as_object_mut() {
        let mut report = serde_json::json!({
            "applied": true,
            "byte_limit": byte_limit,
            "bytes_before": bytes_before.bytes,
            "bytes_after": 0,
            "result_rows_omitted": original_results.saturating_sub(kept_results),
        });
        if bytes_before.is_lower_bound {
            report["bytes_before_is_lower_bound"] = Value::Bool(true);
        }
        let compacted_duplicates =
            object
                .get("results")
                .and_then(Value::as_array)
                .is_some_and(|results| {
                    results.iter().any(|result| {
                        result
                            .pointer("/metadata/duplicate_locations")
                            .and_then(Value::as_array)
                            .and_then(|entries| entries.first())
                            .is_some_and(Value::is_string)
                    })
                });
        if compacted_duplicates {
            report["duplicate_locations"] = Value::String(COMPACT_DUPLICATE_LOCATIONS_DOC.into());
        }
        object.insert("structured_budget".to_string(), report);
    }
}

fn refresh_structured_budget_report(
    value: &mut Value,
    stats: &mut SerializationBudgetStats,
) -> usize {
    // `bytes_after` is self-referential only through its decimal digit count;
    // two refreshes are sufficient to stabilize it without the prior 3-4
    // serializations on every shed row.
    for _ in 0..2 {
        let bytes_after = serialized_json_bytes_counted(value, stats);
        if let Some(report) = value
            .get_mut("structured_budget")
            .and_then(Value::as_object_mut)
        {
            report.insert("bytes_after".to_string(), serde_json::json!(bytes_after));
        }
    }
    serialized_json_bytes_counted(value, stats)
}

fn fit_search_result_rows(
    value: &mut Value,
    max_bytes: usize,
    bytes_before: SerializedSize,
    original_results: usize,
    stats: &mut SerializationBudgetStats,
) {
    let Some(all_results) = value
        .get_mut("results")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
    else {
        return;
    };
    if all_results.len() <= 1 {
        if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
            *results = all_results;
        }
        return;
    }

    // Keep a little headroom for the final `bytes_after` digit update. Each
    // probe serializes once, so 300 rows need at most ten probes instead of
    // hundreds of pop + report stabilization cycles.
    let target = max_bytes.saturating_sub(64);
    // The rows a cut keeps are the API's first rows of the page, shown in
    // the answer's order: then the next page starts at the first row left
    // out. Rows the API did not send (found locally) are the first to go.
    let mut priority: Vec<usize> = (0..all_results.len()).collect();
    priority.sort_by_key(|index| api_row_of(&all_results[*index]).unwrap_or(u64::MAX));
    let keep = |count: usize| -> Vec<Value> {
        let mut chosen: Vec<usize> = priority[..count].to_vec();
        chosen.sort_unstable();
        chosen
            .into_iter()
            .map(|index| all_results[index].clone())
            .collect()
    };
    let mut low = 1usize;
    let mut high = all_results.len();
    let mut best = 1usize;
    while low <= high {
        let middle = low + (high - low) / 2;
        if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
            *results = keep(middle);
        }
        insert_structured_budget_report(value, max_bytes, bytes_before, original_results);
        if serialized_json_size_capped_counted(value, target, stats).bytes <= target {
            best = middle;
            low = middle.saturating_add(1);
        } else {
            if middle == 0 {
                break;
            }
            high = middle - 1;
        }
    }
    if let Some(results) = value.get_mut("results").and_then(Value::as_array_mut) {
        *results = keep(best);
    }
}

/// Bound the structured half of a search response while preserving the fields
/// agents need to act: file/path + line evidence, continuation controls, and
/// compact trust/scope diagnostics. Small payloads are returned byte-for-byte
/// unchanged for backwards compatibility.
fn budget_search_structured_value(value: Value, max_bytes: usize) -> Value {
    let mut stats = SerializationBudgetStats::default();
    budget_search_structured_value_impl(value, max_bytes, &mut stats)
}

#[cfg(test)]
fn budget_search_structured_value_counted(value: Value, max_bytes: usize) -> (Value, usize) {
    let mut stats = SerializationBudgetStats::default();
    let bounded = budget_search_structured_value_impl(value, max_bytes, &mut stats);
    (bounded, stats.attempts)
}

#[cfg(test)]
fn budget_search_structured_value_with_stats(
    value: Value,
    max_bytes: usize,
) -> (Value, SerializationBudgetStats) {
    let mut stats = SerializationBudgetStats::default();
    let bounded = budget_search_structured_value_impl(value, max_bytes, &mut stats);
    (bounded, stats)
}

fn budget_search_structured_value_impl(
    mut value: Value,
    max_bytes: usize,
    stats: &mut SerializationBudgetStats,
) -> Value {
    let max_bytes = max_bytes.max(SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
    sanitize_search_continuation(&mut value);
    let bytes_before = serialized_json_size_capped_counted(&value, max_bytes, stats);
    if bytes_before.bytes <= max_bytes {
        return value;
    }

    let original_results = value
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or_default();
    let mut compact = value;
    if let Some(object) = compact.as_object_mut() {
        if let Some(results) = object.get_mut("results").and_then(Value::as_array_mut) {
            *results = results.iter().map(compact_search_result_value).collect();
        }
        for field in [
            "index_trust",
            "index_health",
            "scope_reliability",
            "scope_diagnostics",
            "active_index_repair",
            "search_explainability",
            "memory_inclusion",
            "skills_enrichment",
            "why_this_result",
            "guidance",
        ] {
            if let Some(value) = object.get_mut(field) {
                *value = if matches!(
                    field,
                    "index_trust" | "index_health" | "scope_reliability" | "scope_diagnostics"
                ) {
                    compact_fixed_control(field, value)
                } else {
                    compact_json_diagnostic(value, 0)
                };
            }
        }
        if let Some(fallback) = object
            .get_mut("memory_docs_fallback")
            .and_then(Value::as_object_mut)
        {
            fallback.remove("docs");
        }
        if let Some(vcs) = object
            .get_mut("vcs_search_results")
            .and_then(Value::as_object_mut)
        {
            if let Some(items) = vcs.get_mut("items").and_then(Value::as_array_mut) {
                items.truncate(5);
                for item in items {
                    *item = compact_json_diagnostic(item, 0);
                }
            }
        }
        if let Some(skills) = object
            .get_mut("matched_skills")
            .and_then(Value::as_array_mut)
        {
            skills.truncate(10);
            for skill in skills {
                *skill = compact_json_diagnostic(skill, 0);
            }
        }
        if let Some(files) = object
            .get_mut("session_dirty_files")
            .and_then(Value::as_object_mut)
            .and_then(|dirty| dirty.get_mut("files"))
            .and_then(Value::as_array_mut)
        {
            files.truncate(20);
        }
    }

    insert_structured_budget_report(&mut compact, max_bytes, bytes_before, original_results);
    if serialized_json_size_capped_counted(&compact, max_bytes, stats).bytes > max_bytes {
        fit_search_result_rows(
            &mut compact,
            max_bytes,
            bytes_before,
            original_results,
            stats,
        );
        insert_structured_budget_report(&mut compact, max_bytes, bytes_before, original_results);
    }
    if serialized_json_size_capped_counted(&compact, max_bytes, stats).bytes <= max_bytes
        && refresh_structured_budget_report(&mut compact, stats) <= max_bytes
    {
        return compact;
    }

    // Optional enrichments are useful but must never displace the first source
    // location or continuation/trust controls.
    if let Some(object) = compact.as_object_mut() {
        for field in [
            "vcs_search_results",
            "memory_docs_fallback",
            "matched_skills",
            "session_dirty_files",
            "skills_enrichment",
            "search_explainability",
            "hot_path_hint",
            "local_path_probe",
            "project_map_route",
        ] {
            object.remove(field);
        }
    }
    insert_structured_budget_report(&mut compact, max_bytes, bytes_before, original_results);
    if serialized_json_size_capped_counted(&compact, max_bytes, stats).bytes <= max_bytes
        && refresh_structured_budget_report(&mut compact, stats) <= max_bytes
    {
        return compact;
    }

    const CONTROL_FIELDS: &[&str] = &[
        "query",
        "mode",
        "workspace_id",
        "project_id",
        "total",
        "count",
        "result_count",
        "has_more",
        "next_offset",
        "next_cursor",
        "count_is_lower_bound",
        "query_time_ms",
        "scope_valid",
        "scope_reliability",
        "fallback_used",
        "fallback_reason",
        "index_state",
        "index_freshness",
        "index_trust",
        "index_health",
        "scope_diagnostics",
        "project_routing_warning",
        "index_origin_warning",
        "raw_evidence_first",
        "degraded",
        "degradation_reason",
        "degradation_message",
        "guidance_latency_ms",
        "retrieval_latency_ms",
        "navigator_latency_ms",
        "total_latency_ms",
        "code_evidence_count",
        "memory_evidence_count",
        "grounding_handle",
        "grounding_base_reused",
        "continuation_unavailable",
        "continuation_protocol_violation",
        "continuation_cursor_bytes",
        "max_valid_cursor_bytes",
        "wire_tokenizer",
    ];
    let mut minimal = serde_json::Map::new();
    if let Some(source) = compact.as_object() {
        for field in CONTROL_FIELDS {
            if let Some(value) = source.get(*field) {
                let value = match *field {
                    // Valid cursors are opaque protocol values: preserve them
                    // byte-for-byte. Invalid ones were removed above.
                    "next_cursor" => value.clone(),
                    "index_trust" | "index_health" | "scope_reliability" | "scope_diagnostics" => {
                        compact_fixed_control(field, value)
                    }
                    "grounding_handle" => bounded_scalar(value, 1_024).unwrap_or(Value::Null),
                    _ => bounded_scalar(value, 240).unwrap_or(Value::Null),
                };
                minimal.insert((*field).to_string(), value);
            }
        }
        if let Some(paths) = source.get("paths").and_then(Value::as_array) {
            minimal.insert(
                "paths".to_string(),
                Value::Array(
                    paths
                        .iter()
                        .filter_map(Value::as_str)
                        .take(COMPACT_PATHS_KEPT)
                        .map(|path| Value::String(truncate_json_string(path, 512)))
                        .collect(),
                ),
            );
        }
        if let Some(results) = source.get("results").and_then(Value::as_array) {
            // The row with the first place in the API's page, so the next
            // page starts after it.
            let first = results
                .iter()
                .min_by_key(|row| api_row_of(row).unwrap_or(u64::MAX))
                .cloned();
            minimal.insert(
                "results".to_string(),
                Value::Array(first.into_iter().collect()),
            );
        }
    }
    // The caveats are kept while a row is: bounded, never dropped.
    minimal.extend(bounded_caveats(&compact, 240));
    let mut minimal = Value::Object(minimal);
    insert_structured_budget_report(&mut minimal, max_bytes, bytes_before, original_results);
    if refresh_structured_budget_report(&mut minimal, stats) <= max_bytes {
        return minimal;
    }

    // Rebuild a fixed-schema evidence envelope. No arbitrary upstream object
    // keys or unbounded strings survive this point.
    let first_result = minimal
        .get("results")
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .map(hard_search_result_value);
    let first_path = minimal
        .get("paths")
        .and_then(Value::as_array)
        .and_then(|paths| paths.first())
        .and_then(Value::as_str)
        .map(|path| Value::String(truncate_json_string(path, 512)));
    let mut hard_object = serde_json::Map::new();
    for field in [
        "total",
        "count",
        "result_count",
        "has_more",
        "next_offset",
        "count_is_lower_bound",
        // What says how far the surviving row can be trusted.
        "mode",
        "fallback_used",
        "fallback_reason",
        "scope_valid",
        "continuation_unavailable",
        "continuation_protocol_violation",
        "continuation_cursor_bytes",
        "max_valid_cursor_bytes",
        "guidance_latency_ms",
        "retrieval_latency_ms",
        "navigator_latency_ms",
        "total_latency_ms",
        "code_evidence_count",
        "memory_evidence_count",
    ] {
        if let Some(value) = minimal
            .get(field)
            .and_then(|value| bounded_scalar(value, 128))
        {
            hard_object.insert(field.to_string(), value);
        }
    }
    if let Some(cursor) = minimal.get("next_cursor").and_then(Value::as_str) {
        hard_object.insert("next_cursor".to_string(), Value::String(cursor.to_string()));
    }
    for field in ["index_trust", "scope_reliability", "scope_diagnostics"] {
        if let Some(value) = minimal.get(field) {
            hard_object.insert(field.to_string(), compact_essential_control(field, value));
        }
    }
    hard_object.extend(bounded_caveats(&minimal, 160));
    hard_object.insert(
        "paths".to_string(),
        Value::Array(first_path.into_iter().collect()),
    );
    hard_object.insert(
        "results".to_string(),
        Value::Array(first_result.into_iter().collect()),
    );
    let mut hard = Value::Object(hard_object);
    insert_structured_budget_report(&mut hard, max_bytes, bytes_before, original_results);
    if let Some(report) = hard
        .get_mut("structured_budget")
        .and_then(Value::as_object_mut)
    {
        report.insert("hard_truncation".to_string(), Value::Bool(true));
    }
    if refresh_structured_budget_report(&mut hard, stats) > max_bytes {
        if let Some(result) = hard
            .get_mut("results")
            .and_then(Value::as_array_mut)
            .and_then(|results| results.first_mut())
            .and_then(Value::as_object_mut)
        {
            result.retain(|field, _| {
                matches!(
                    field.as_str(),
                    "id" | "file_path"
                        | "path"
                        | "start_line"
                        | "end_line"
                        | "location"
                        | "project_id"
                        | "unverified"
                        | "source"
                )
            });
        }
    }
    if refresh_structured_budget_report(&mut hard, stats) <= max_bytes {
        return hard;
    }

    // Last-resort runtime envelope. Every carried value is now either a fixed
    // scalar, a <=5,654-byte valid cursor, or a <=128-character source
    // location. This branch is intentionally executable in release builds;
    // correctness does not depend on debug assertions.
    let cursor = hard.get("next_cursor").cloned();
    let continuation_unavailable = hard.get("continuation_unavailable").cloned();
    let continuation_protocol_violation = hard
        .get("continuation_protocol_violation")
        .and_then(Value::as_str)
        .map(|reason| Value::String(truncate_json_string(reason, 64)));
    let essential_result = hard
        .get("results")
        .and_then(Value::as_array)
        .and_then(|results| results.first())
        .map(|result| {
            let mut essential = serde_json::Map::new();
            if let Some(source) = result.as_object() {
                for field in ["file_path", "path", "location"] {
                    if let Some(Value::String(path)) = source.get(field) {
                        essential.insert(
                            field.to_string(),
                            Value::String(truncate_json_string(path, 128)),
                        );
                        break;
                    }
                }
                for field in ["start_line", "end_line", "unverified", API_ROW_KEY] {
                    if let Some(value) =
                        source.get(field).and_then(|value| bounded_scalar(value, 0))
                    {
                        essential.insert(field.to_string(), value);
                    }
                }
                // Whose row it is, in its fixed bound.
                if let Some(Value::String(project)) = source.get("project_id") {
                    essential.insert(
                        "project_id".to_string(),
                        Value::String(truncate_json_string(project, 64)),
                    );
                }
            }
            Value::Object(essential)
        });
    let essential_index_trust = hard
        .get("index_trust")
        .and_then(|value| {
            compact_object_fields(
                value,
                &[
                    ("project_id", 64),
                    ("committed_generation", 32),
                    ("result_generation_coverage_complete", 8),
                    ("result_generation_consistent", 8),
                ],
            )
        })
        .map(Value::Object);
    let essential_scope_reliability = hard
        .get("scope_reliability")
        .and_then(|value| {
            compact_object_fields(
                value,
                &[
                    ("usable", 8),
                    ("scope_match", 8),
                    ("scope_invalid", 8),
                    ("reason", 64),
                ],
            )
        })
        .map(Value::Object);
    let essential_scope_diagnostics = hard
        .get("scope_diagnostics")
        .and_then(|value| {
            compact_object_fields(
                value,
                &[
                    ("scope_valid", 8),
                    ("fallback_used", 8),
                    ("project_index_state", 64),
                    ("remediation_attempted", 8),
                ],
            )
        })
        .map(Value::Object);
    let mut absolute = serde_json::json!({
        "next_cursor": cursor.clone(),
        // What the answer is: its mode and how many rows it has.
        "mode": hard.get("mode").and_then(|value| bounded_scalar(value, 32)),
        "total": hard.get("total").and_then(|value| bounded_scalar(value, 0)),
        "continuation_unavailable": continuation_unavailable.clone(),
        "continuation_protocol_violation": continuation_protocol_violation.clone(),
        "index_trust": essential_index_trust.clone(),
        "scope_reliability": essential_scope_reliability.clone(),
        "scope_diagnostics": essential_scope_diagnostics.clone(),
        "results": essential_result.clone().into_iter().collect::<Vec<_>>(),
        "structured_budget": {
            "applied": true,
            "hard_truncation": true,
            "absolute_envelope": true,
            "byte_limit": max_bytes,
            "bytes_before": bytes_before.bytes,
            "bytes_after": 0,
            "result_rows_omitted": original_results.saturating_sub(1),
        }
    });
    if refresh_structured_budget_report(&mut absolute, stats) <= max_bytes {
        return absolute;
    }

    let emergency = serde_json::json!({
        "next_cursor": cursor.clone(),
        "continuation_unavailable": continuation_unavailable.clone(),
        "continuation_protocol_violation": continuation_protocol_violation.clone(),
        "index_trust": essential_index_trust.clone(),
        "scope_reliability": essential_scope_reliability.clone(),
        "scope_diagnostics": essential_scope_diagnostics.clone(),
        "results": essential_result.clone().into_iter().collect::<Vec<_>>(),
        "structured_budget": {
            "applied": true,
            "hard_truncation": true,
            "absolute_envelope": "emergency",
            "byte_limit": max_bytes,
        }
    });
    if serialized_json_size_capped_counted(&emergency, max_bytes, stats).bytes <= max_bytes {
        return emergency;
    }

    // A valid producer cursor is at most 5,654 bytes and cannot contain JSON
    // escape-amplifying characters, so this final protocol-only envelope is
    // strictly below the 10KiB structured minimum and preserves it exactly.
    let cursor_unavailable = cursor.is_none();
    let wire_violation = cursor_unavailable.then_some("wire_budget_invariant");
    serde_json::json!({
        "next_cursor": cursor,
        "continuation_unavailable": cursor_unavailable,
        "continuation_protocol_violation": wire_violation,
        "index_trust": essential_index_trust,
        "scope_reliability": essential_scope_reliability,
        "scope_diagnostics": essential_scope_diagnostics,
        "results": essential_result.into_iter().collect::<Vec<_>>(),
    })
}

fn serialized_tool_result_bytes(result: &ToolResult) -> usize {
    let context = crate::wire_tokens::current_wire_response_context();
    let actual_wire = crate::wire_tokens::canonical_tool_result_bytes(result, &context)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX);
    // Retain the pre-existing ToolResult-schema invariant as a conservative
    // compatibility guard for callers/tests that serialize the domain object
    // directly, while actual tokenizer truth uses the transport bytes above.
    actual_wire.max(serialized_size_up_to(result, usize::MAX).bytes)
}

fn search_tool_result_fits(result: &ToolResult, max_wire_bytes: usize) -> bool {
    serialized_tool_result_bytes(result) <= max_wire_bytes
}

fn precap_search_text(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }

    let had_cache_marker = text.contains("[SEARCH_CACHED]");
    const OMISSION: &str =
        "\n[WIRE_BUDGET] Additional search prose was omitted before envelope fitting.";
    const CACHE: &str = "\n[SEARCH_CACHED] Cached response (wire-budgeted).\n";
    let suffix_bytes = OMISSION.len() + if had_cache_marker { CACHE.len() } else { 0 };
    let mut keep_bytes = max_bytes.saturating_sub(suffix_bytes);
    while keep_bytes > 0 && !text.is_char_boundary(keep_bytes) {
        keep_bytes -= 1;
    }
    text.truncate(keep_bytes);
    text.push_str(OMISSION);
    if had_cache_marker {
        text.push_str(CACHE);
    }
    text
}

fn wire_bounded_text_candidate(text: &str, keep_bytes: usize, had_cache_marker: bool) -> String {
    let mut candidate = text[..keep_bytes].to_string();
    if keep_bytes < text.len() {
        candidate.push_str(
            "\n[WIRE_BUDGET] Additional search prose was omitted; actionable evidence and controls remain in structured content.",
        );
    }
    if had_cache_marker && !candidate.contains("[SEARCH_CACHED]") {
        candidate.push_str("\n[SEARCH_CACHED] Cached response (wire-budgeted).\n");
    }
    candidate
}

fn fit_search_text_to_wire(text: &str, structured: &Value, max_wire_bytes: usize) -> String {
    let had_cache_marker = text.contains("[SEARCH_CACHED]");
    let mut boundaries = Vec::with_capacity(text.len().min(max_wire_bytes) + 1);
    boundaries.push(0);
    boundaries.extend(text.char_indices().skip(1).map(|(index, _)| index));
    if boundaries.last().copied() != Some(text.len()) {
        boundaries.push(text.len());
    }

    let mut low = 0usize;
    let mut high = boundaries.len().saturating_sub(1);
    let mut best = String::new();
    while low <= high {
        let middle = low + (high - low) / 2;
        let candidate_text =
            wire_bounded_text_candidate(text, boundaries[middle], had_cache_marker);
        let candidate = ToolResult::with_structured(candidate_text.clone(), structured.clone());
        if search_tool_result_fits(&candidate, max_wire_bytes) {
            best = candidate_text;
            low = middle.saturating_add(1);
        } else if middle == 0 {
            break;
        } else {
            high = middle - 1;
        }
    }
    best
}

/// Apply the final, combined search `ToolResult` envelope after every footer,
/// diagnostic, guidance target, and cache marker has been added. The limit is
/// exact serialized JSON bytes for `ToolResult`; it is intentionally described
/// as a transport proxy rather than tokenizer truth.
fn budget_search_tool_payload_at_limit(
    text: String,
    mut structured: Value,
    max_wire_bytes: usize,
) -> (String, Value) {
    // The page this answer shows, and its rows and paths before any cut.
    let page = structured
        .as_object_mut()
        .and_then(|object| object.remove(PAGE_KEY));
    let rows_before: Vec<u64> = structured
        .get("results")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(api_row_of).collect())
        .unwrap_or_default();
    let paths_before = structured
        .get("paths")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let (text, mut structured) =
        budget_search_tool_payload_fitted(text, structured, max_wire_bytes);
    if let Some(page) = page.as_ref() {
        settle_cut_continuation(&mut structured, page, &rows_before, paths_before);
    }
    let text = retarget_cursor_note(text, &structured);
    strip_api_row_tags(&mut structured);
    (text, structured)
}

fn budget_search_tool_payload_fitted(
    text: String,
    structured: Value,
    max_wire_bytes: usize,
) -> (String, Value) {
    let max_wire_bytes = max_wire_bytes.max(SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN);
    let text = precap_search_text(text, max_wire_bytes.saturating_mul(2));
    let structured_limit = search_structured_output_budget()
        .min((max_wire_bytes / 2).max(SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN));
    let mut structured = budget_search_structured_value(structured, structured_limit);

    let initial = ToolResult::with_structured(text.clone(), structured.clone());
    if search_tool_result_fits(&initial, max_wire_bytes) {
        return (text, structured);
    }

    let mut best = fit_search_text_to_wire(&text, &structured, max_wire_bytes);

    let bounded = ToolResult::with_structured(best.clone(), structured.clone());
    if search_tool_result_fits(&bounded, max_wire_bytes) {
        return (best, structured);
    }

    // Runtime fallback for future changes to ToolResult wrapper overhead.
    // Rebuild the structured side at the fixed minimum, then solve the text
    // allowance again. The 12KiB wire minimum carries the 10KiB fixed
    // actionable/control envelope plus wrapper and compact prose.
    structured = budget_search_structured_value(structured, SEARCH_STRUCTURED_OUTPUT_BUDGET_MIN);
    best = fit_search_text_to_wire(&text, &structured, max_wire_bytes);
    let bounded = ToolResult::with_structured(best.clone(), structured.clone());
    if search_tool_result_fits(&bounded, max_wire_bytes) {
        return (best, structured);
    }

    // Fully deterministic last resort. The structured limiter has already
    // reduced arbitrary input to a <=10KiB fixed envelope.
    (String::new(), structured)
}

fn budget_search_tool_payload(text: String, structured: Value) -> (String, Value) {
    budget_search_tool_payload_at_limit(text, structured, search_tool_result_wire_budget())
}

fn bounded_search_tool_result(text: impl Into<String>, structured: Value) -> ToolResult {
    let (text, structured) = budget_search_tool_payload(text.into(), structured);
    let result = ToolResult::with_structured(text, structured);
    if serialized_tool_result_bytes(&result) <= search_tool_result_wire_budget() {
        return result;
    }

    // Do not leave correctness to a debug assertion: if the ToolResult schema
    // grows unexpectedly, return a small explicit protocol envelope.
    ToolResult::with_structured(
        "[WIRE_BUDGET] Search response could not fit the configured transport envelope.",
        serde_json::json!({
            "results": [],
            "continuation_unavailable": true,
            "continuation_protocol_violation": "tool_result_wire_budget_invariant",
            "wire_budget": {
                "applied": true,
                "byte_limit": search_tool_result_wire_budget(),
                "proxy": "serialized_tool_result_json_bytes",
            }
        }),
    )
}

/// Enforce the same final envelope for search lanes that start from a complete
/// `ToolResult` (currently the plan-restriction result). This deliberately
/// preserves the original error bit while routing oversized text/structured
/// data through the exact same serialized-wire proxy as ordinary search hits.
fn bounded_existing_search_tool_result(result: ToolResult) -> ToolResult {
    bounded_existing_search_tool_result_at_limit(result, search_tool_result_wire_budget())
}

fn bounded_existing_search_tool_result_at_limit(
    mut result: ToolResult,
    max_wire_bytes: usize,
) -> ToolResult {
    let max_wire_bytes = max_wire_bytes.max(SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN);
    if search_tool_result_fits(&result, max_wire_bytes) {
        return result;
    }

    let is_error = result.is_error;
    let text = result
        .content
        .iter()
        .filter_map(|item| match item {
            mcp_types::tool::ContentItem::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let structured = result
        .structured_content
        .take()
        .unwrap_or_else(|| serde_json::json!({ "results": [] }));
    let (text, structured) = budget_search_tool_payload_at_limit(text, structured, max_wire_bytes);
    let mut bounded = ToolResult::with_structured(text, structured);
    bounded.is_error = is_error;
    if search_tool_result_fits(&bounded, max_wire_bytes) {
        return bounded;
    }

    let mut fallback = ToolResult::with_structured(
        "[WIRE_BUDGET] Search response could not fit the configured transport envelope.",
        serde_json::json!({
            "results": [],
            "continuation_unavailable": true,
            "continuation_protocol_violation": "tool_result_wire_budget_invariant",
            "wire_budget": {
                "applied": true,
                "byte_limit": max_wire_bytes,
                "proxy": "serialized_tool_result_json_bytes",
            }
        }),
    );
    fallback.is_error = is_error;
    if search_tool_result_fits(&fallback, max_wire_bytes) {
        fallback
    } else {
        let mut text_only = ToolResult::text(
            "[WIRE_BUDGET] Search response was omitted because the transport envelope is too small.",
        );
        text_only.is_error = is_error;
        text_only
    }
}

#[derive(Clone)]
struct SearchWireTokenizerPolicy {
    decision: crate::wire_tokens::RolloutDecision,
    context: crate::wire_tokens::WireResponseContext,
}

fn search_tokenizer_canary_key(
    caller_identity: Option<&str>,
    workspace_id: Option<&str>,
    project_id: Option<&str>,
    session_id: Option<&str>,
    input: &SearchInput,
) -> String {
    crate::wire_tokens::stable_cohort_key(
        caller_identity,
        workspace_id,
        project_id,
        session_id,
        &input.query,
    )
}

fn search_result_text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|item| match item {
            mcp_types::tool::ContentItem::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Apply exact counting only after cache markers, Guided diagnostics, cursor
/// controls, and all other final response shaping. Enforcement repeatedly
/// invokes the existing semantic byte compactor; serialized JSON/token vectors
/// are never sliced.
fn apply_search_wire_tokenizer(
    result: ToolResult,
    policy: &SearchWireTokenizerPolicy,
) -> ToolResult {
    apply_search_wire_tokenizer_with_budget(result, policy, None)
}

fn stamp_guided_total_latency(result: &mut ToolResult, budget: GuidedExecutionBudget) -> i64 {
    let elapsed_ms = budget.elapsed_ms();
    if let Some(object) = result
        .structured_content
        .as_mut()
        .and_then(Value::as_object_mut)
    {
        object.insert(
            "total_latency_ms".to_string(),
            serde_json::json!(elapsed_ms),
        );
    }
    elapsed_ms
}

fn apply_search_wire_tokenizer_with_budget(
    result: ToolResult,
    policy: &SearchWireTokenizerPolicy,
    guided_budget: Option<GuidedExecutionBudget>,
) -> ToolResult {
    apply_search_wire_tokenizer_at_limit(
        result,
        policy,
        guided_budget,
        search_tool_result_wire_budget(),
    )
}

fn search_exact_fail_honest_result(
    is_error: bool,
    context: &crate::wire_tokens::WireResponseContext,
    target_tokens: usize,
) -> ToolResult {
    let mut fallback = ToolResult::text(
        "[WIRE_BUDGET] Exact search response exceeded this token envelope; evidence was omitted. Retry with a narrower query/output_format or a larger wire budget.",
    );
    fallback.is_error = is_error;
    let outcome = match crate::wire_tokens::measure_tool_result(
        &fallback,
        context,
        "search_tool_result_fail_honest",
    ) {
        Some(measurement) if measurement.exact_tokens <= target_tokens => "fallback_within_target",
        Some(_) => "irreducible_transport_floor",
        None => "measurement_unavailable",
    };
    crate::wire_tokens::record_hard_floor_resolution("search", outcome);
    fallback
}

/// Known limit (open): under exact token enforcement (off by default) this
/// calls the payload budget again at a smaller limit on an answer whose row
/// places were already removed, so a row cut there is cut in the answer's
/// order and `next_offset` is not moved: the rows between are skipped. Fix
/// that before switching enforcement on.
fn apply_search_wire_tokenizer_at_limit(
    result: ToolResult,
    policy: &SearchWireTokenizerPolicy,
    guided_budget: Option<GuidedExecutionBudget>,
    max_wire_bytes: usize,
) -> ToolResult {
    let max_wire_bytes = max_wire_bytes.max(SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN);
    let mut proxy_result = bounded_existing_search_tool_result_at_limit(result, max_wire_bytes);
    if let Some(budget) = guided_budget {
        // Proxy shaping is part of the advertised latency. Stamp only after it
        // has completed, and before any final exact measurement consumes the
        // concrete whole-wire bytes.
        stamp_guided_total_latency(&mut proxy_result, budget);
    }
    if !policy.decision.measure_exact || !crate::wire_tokens::o200k_is_warm() {
        return proxy_result;
    }

    // Shadow and unselected enforcement are measured once at the final
    // transport boundary, on the concrete bytes the caller receives.
    if !policy.decision.enforce_exact {
        return proxy_result;
    }

    // `wire_tokenizer` is server-owned accounting metadata. Remove any stale
    // upstream value before exact enforcement so a report-skipping hard-floor
    // path cannot accidentally return an unverified enforcement claim.
    crate::wire_tokens::remove_fixed_point_report(&mut proxy_result);
    let target_tokens = max_wire_bytes.div_ceil(4);
    let Some(before) = crate::wire_tokens::measure_tool_result(
        &proxy_result,
        &policy.context,
        "search_tool_result",
    ) else {
        return search_exact_fail_honest_result(
            proxy_result.is_error,
            &policy.context,
            target_tokens,
        );
    };
    let mut result = proxy_result.clone();
    let report_reserve = if policy.context.include_structured && result.structured_content.is_some()
    {
        crate::wire_tokens::REPORT_TOKEN_RESERVE
    } else {
        0
    };
    let enforcement_target = target_tokens.saturating_sub(report_reserve).max(1);
    let base_text = search_result_text(&result);
    let base_structured = result
        .structured_content
        .clone()
        .unwrap_or_else(|| serde_json::json!({ "results": [] }));
    let is_error = result.is_error;
    let mut byte_limit = max_wire_bytes
        .saturating_sub(report_reserve.saturating_mul(4))
        .max(SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN);
    let mut iterations = 0usize;

    if report_reserve > 0 {
        let (text, structured) = budget_search_tool_payload_at_limit(
            base_text.clone(),
            base_structured.clone(),
            byte_limit,
        );
        result = ToolResult::with_structured(text, structured);
        result.is_error = is_error;
    }

    for _ in 0..8 {
        let Some(measurement) = crate::wire_tokens::measure_tool_result(
            &result,
            &policy.context,
            "search_tool_result_enforce",
        ) else {
            return search_exact_fail_honest_result(
                result.is_error,
                &policy.context,
                target_tokens,
            );
        };
        if measurement.exact_tokens <= enforcement_target {
            break;
        }
        let scaled = byte_limit
            .saturating_mul(enforcement_target)
            .checked_div(measurement.exact_tokens.max(1))
            .unwrap_or(SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN);
        let next = scaled
            .min(byte_limit.saturating_sub(1))
            .max(SEARCH_TOOL_RESULT_WIRE_BUDGET_MIN);
        if next >= byte_limit {
            break;
        }
        byte_limit = next;
        iterations += 1;
        let (text, structured) = budget_search_tool_payload_at_limit(
            base_text.clone(),
            base_structured.clone(),
            byte_limit,
        );
        result = ToolResult::with_structured(text, structured);
        result.is_error = is_error;
    }

    if let Some(budget) = guided_budget {
        // This is the latest mutable boundary: the timestamp itself is now
        // included in the final exact count and fixed-point report.
        stamp_guided_total_latency(&mut result, budget);
    }
    let Some(final_measurement) = crate::wire_tokens::measure_tool_result(
        &result,
        &policy.context,
        "search_tool_result_final",
    ) else {
        return search_exact_fail_honest_result(result.is_error, &policy.context, target_tokens);
    };
    if final_measurement.exact_tokens > enforcement_target {
        if final_measurement.exact_tokens <= target_tokens {
            crate::wire_tokens::record_hard_floor_resolution(
                "search",
                "report_omitted_within_target",
            );
            return result;
        }
        return search_exact_fail_honest_result(result.is_error, &policy.context, target_tokens);
    }

    let _ = crate::wire_tokens::attach_fixed_point_report(
        &mut result,
        policy.decision,
        &policy.context,
        "search_tool_result_reported",
        crate::wire_tokens::EnforcementReport {
            target_tokens,
            before: Some(before),
            iterations,
            hard_floor_exceeded: false,
        },
    );

    let Some(reported_measurement) = crate::wire_tokens::measure_tool_result(
        &result,
        &policy.context,
        "search_tool_result_post_report",
    ) else {
        crate::wire_tokens::remove_fixed_point_report(&mut result);
        return search_exact_fail_honest_result(result.is_error, &policy.context, target_tokens);
    };
    if reported_measurement.exact_tokens <= target_tokens
        && crate::wire_tokens::fixed_point_report_is_truthful(
            &result,
            policy.decision,
            target_tokens,
            reported_measurement,
        )
    {
        return result;
    }

    let report_removed = crate::wire_tokens::remove_fixed_point_report(&mut result);
    let Some(without_report) = crate::wire_tokens::measure_tool_result(
        &result,
        &policy.context,
        "search_tool_result_without_report",
    ) else {
        return search_exact_fail_honest_result(result.is_error, &policy.context, target_tokens);
    };
    if without_report.exact_tokens <= target_tokens {
        crate::wire_tokens::record_hard_floor_resolution(
            "search",
            if report_removed {
                "report_removed_within_target"
            } else {
                "report_omitted_within_target"
            },
        );
        return result;
    }

    search_exact_fail_honest_result(result.is_error, &policy.context, target_tokens)
}

/// Multi-word natural-language phrase detection for escalation guards.
///
/// Queries like "fable-5 effort high max slack" are keyword bags / NL
/// phrases, not literals: escalating them to exhaustive mode lets BM25
/// tokenization match on ANY single token and return hundreds of low-relevance
/// rows. Exhaustive escalation must be reserved for identifier/literal-shaped
/// queries where per-line completeness is meaningful.
fn is_natural_language_phrase_query(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.split_whitespace().count() < 3 {
        return false;
    }
    extract_quoted_literal(trimmed).is_none()
        && !contains_code_identifiers(trimmed)
        && !contains_code_syntax_markers(trimmed)
        && !is_glob_like(trimmed)
        && !has_regex_characters(trimmed)
}

/// Compare a project's indexed root path (from API metadata) with the local
/// session folder, tolerating separator (`\` vs `/`), trailing-slash, and
/// case differences. Nested checkouts (one path is a prefix of the other)
/// count as matching. A Windows-rooted index (`C:\Users\me\dev\repo`)
/// checked against a Linux folder (`/home/me/dev/repo`) must NOT match —
/// that is exactly the cross-machine phantom-path case this guards against.
fn indexed_root_matches_local_folder(indexed_root: &str, local_folder: &str) -> bool {
    fn normalize(path: &str) -> String {
        let mut normalized = path.trim().replace('\\', "/");
        while normalized.ends_with('/') && normalized.len() > 1 {
            normalized.pop();
        }
        normalized.to_lowercase()
    }

    let indexed = normalize(indexed_root);
    let local = normalize(local_folder);
    if indexed.is_empty() || local.is_empty() {
        return true;
    }
    indexed == local
        || indexed.starts_with(&format!("{}/", local))
        || local.starts_with(&format!("{}/", indexed))
}

fn normalized_scope_label(value: &str) -> Option<String> {
    let normalized: String = value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn normalized_path_leaf(path: &str) -> Option<String> {
    path.trim()
        .replace('\\', "/")
        .trim_matches('/')
        .rsplit('/')
        .find(|part| !part.trim().is_empty())
        .and_then(normalized_scope_label)
}

fn can_auto_repair_index_root_mismatch(
    indexed_root: &str,
    local_folder: &str,
    project_name: Option<&str>,
    resolved_project_id: Option<Uuid>,
    resolved_folder_project_id: Option<Uuid>,
    local_index_project_id: Option<Uuid>,
) -> bool {
    let Some(resolved_project_id) = resolved_project_id else {
        return false;
    };

    if resolved_folder_project_id == Some(resolved_project_id)
        || local_index_project_id == Some(resolved_project_id)
    {
        return true;
    }

    let local_leaf = normalized_path_leaf(local_folder);
    if local_leaf.is_none() {
        return false;
    }

    if normalized_path_leaf(indexed_root) == local_leaf {
        return true;
    }

    project_name
        .and_then(normalized_scope_label)
        .is_some_and(|name| Some(name) == local_leaf)
}

/// Check if a query appears to be an identifier/symbol.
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

fn contains_code_syntax_markers(query: &str) -> bool {
    query.contains("::")
        || query.contains("->")
        || query.contains("=>")
        || query.contains('(')
        || query.contains(')')
        || query.contains('{')
        || query.contains('}')
        || query.contains('[')
        || query.contains(']')
        || query.contains('/')
        || query.contains('"')
        || query.contains('\'')
}

/// Detect whether a multi-word query contains code-like identifiers (camelCase,
/// PascalCase with internal caps, snake_case, UPPER_CASE, dotted paths, `::`)
/// that signal keyword/hybrid would outperform pure semantic search.
///
/// Title-case words like "Search" or "Two-Phase" are NOT counted — they are
/// common English, not code identifiers. We require internal uppercase
/// (e.g. "UserService" has U inside), underscores, or code punctuation.
fn contains_code_identifiers(query: &str) -> bool {
    query.split_whitespace().any(|token| {
        if token.len() < 3 {
            return false;
        }
        let stripped =
            token.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != ':' && c != '.');

        let has_snake =
            stripped.contains('_') && stripped.chars().all(|c| c.is_alphanumeric() || c == '_');

        // camelCase / PascalCase: must have an uppercase letter that isn't the
        // very first character (ruling out plain title-case English words).
        let has_internal_upper = stripped.len() >= 3
            && stripped.chars().skip(1).any(|c| c.is_uppercase())
            && stripped.chars().any(|c| c.is_lowercase())
            && stripped
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == ':' || c == '.');

        let has_code_punct = stripped.contains("::")
            || stripped.contains("->")
            || stripped.contains("=>")
            || (stripped.contains('.') && stripped.chars().filter(|&c| c == '.').count() >= 2);

        has_snake || has_internal_upper || has_code_punct
    })
}

const UI_COMPONENT_TERMS: &[&str] = &[
    "component",
    "modal",
    "dialog",
    "button",
    "page",
    "view",
    "panel",
    "sidebar",
    "navigation",
    "route",
    "palette",
    "menu",
    "dropdown",
    "tooltip",
    "popover",
    "drawer",
    "header",
    "footer",
    "layout",
    "widget",
    "card",
    "tab",
    "form",
    "input",
    "select",
    "checkbox",
    "toggle",
    "switch",
    "search",
    "filter",
    "table",
    "list",
    "grid",
    "chart",
    "dashboard",
    "toolbar",
    "breadcrumb",
    "stepper",
    "wizard",
    "carousel",
    "slider",
    "progress",
    "spinner",
    "skeleton",
    "avatar",
    "badge",
    "chip",
    "tag",
    "alert",
    "toast",
    "snackbar",
    "banner",
    "hook",
    "provider",
    "context",
    "store",
    "reducer",
    "action",
    "handler",
    "controller",
    "middleware",
    "interceptor",
    "guard",
    "resolver",
    "service",
    "factory",
    "adapter",
    "bridge",
    "proxy",
    "command",
    "shortcut",
    "keybinding",
    "scroll",
    "overflow",
];

fn contains_ui_component_terms(lower_query: &str) -> bool {
    UI_COMPONENT_TERMS
        .iter()
        .any(|term| lower_query.contains(term))
}

/// Whether a part of a query, read as written, names a symbol: it holds `_`,
/// or it is a camelCase part (a capital after its first letter and a
/// lowercase letter: `lockKey`, `UserService`) of a `::`-qualified name
/// (`qualified`). Outside such a name a capital inside a word is as often a
/// product, an error class or a file in a path, and names no symbol.
fn symbol_token_is_meaningful(part: &str, qualified: bool) -> bool {
    if part.len() < 3 || part.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if SYMBOL_ANCHOR_STOPWORDS.contains(&part.to_lowercase().as_str()) {
        return false;
    }

    part.contains('_')
        || (qualified
            && part.chars().skip(1).any(char::is_uppercase)
            && part.chars().any(char::is_lowercase))
}

/// Whether a token is a `::`-qualified name: two or more parts, each an
/// identifier (`Session::Save`, `Net::HTTP`, `tokio::spawn`), and not an
/// IPv6 address (`fe80::a1b2`, every part hexadecimal).
fn is_qualified_symbol_name(token: &str) -> bool {
    let parts: Vec<&str> = token.split("::").collect();
    parts.len() >= 2
        && parts.iter().all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        && !parts
            .iter()
            .all(|part| part.chars().all(|c| c.is_ascii_hexdigit()))
}

fn extract_symbol_anchor_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    // A `::`-qualified name counts (whole, and by the case of its parts)
    // only when it is the whole query: `Session::Save`, `` `tokio::spawn` ``,
    // `store/repo.go::SharedHelper`. In a message, a log line or a question
    // it is one word among others, and refactor, which is sent the whole
    // query, cannot look it up there.
    let one_word = !normalized_symbol_retry_query(query).contains(char::is_whitespace);

    let push_token = |token: &str, out: &mut Vec<String>| {
        // A `::`-qualified name is an anchor whole; its parts are read as
        // written (case tells a camelCase part apart). Anchors are kept
        // lowercased, as rows are matched against them.
        let name = token.trim_matches(':');
        let qualified = one_word && is_qualified_symbol_name(name);
        if qualified {
            let whole = name.to_lowercase();
            if !out.contains(&whole) {
                out.push(whole);
            }
        }
        let parts = if qualified { name } else { token };
        for part in parts.split("::") {
            let part = part.trim();
            let normalized = part.to_lowercase();
            if symbol_token_is_meaningful(part, qualified) && !out.contains(&normalized) {
                out.push(normalized);
            }
        }
    };

    for ch in query.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == ':' {
            current.push(ch);
            continue;
        }

        if !current.is_empty() {
            push_token(&current, &mut terms);
            current.clear();
        }
    }

    if !current.is_empty() {
        push_token(&current, &mut terms);
    }

    terms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    terms
}

fn looks_like_symbol_anchor_query(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return false;
    }
    // A question is ranked by the API whatever it mentions: one that names
    // a symbol is not a lookup of that symbol.
    if classify_query(trimmed) == QueryKind::Sentence {
        return false;
    }
    if is_glob_like(trimmed) || has_regex_characters(trimmed) {
        return false;
    }
    if !contains_code_syntax_markers(trimmed) {
        return false;
    }

    !extract_symbol_anchor_terms(trimmed).is_empty()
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

/// Check if a query looks like a glob pattern.
fn is_glob_like(query: &str) -> bool {
    let trimmed = query.trim();
    trimmed.contains('*') || (trimmed.contains('?') && !trimmed.ends_with('?'))
}

/// Check if the query asks for a count.
fn is_count_query(query_lower: &str) -> bool {
    COUNT_QUERY_PREFIXES
        .iter()
        .any(|prefix| query_lower.starts_with(prefix))
        || (query_lower.contains("how many") && query_lower.contains("are there"))
}

/// Check if the query asks for all occurrences.
fn is_all_matches_query(query_lower: &str) -> bool {
    ALL_MATCH_KEYWORDS.iter().any(|kw| query_lower.contains(kw))
}

/// Check if the query implies team/cross-project intent.
fn is_team_query(query_lower: &str) -> bool {
    TEAM_QUERY_KEYWORDS
        .iter()
        .any(|kw| query_lower.contains(kw))
}

fn should_allow_workspace_scope_fallback(
    requested_mode: SearchMode,
    query: &str,
    has_project_scope_candidates: bool,
) -> bool {
    if requested_mode == SearchMode::Team {
        return true;
    }

    if !has_project_scope_candidates {
        return true;
    }

    let query_lower = query.trim().to_lowercase();
    is_team_query(&query_lower)
}

/// Whether a search whose project-scoped candidates all failed (NotFound /
/// Forbidden) may self-heal by retrying at a broader scope.
///
/// The retry exists for a stale session `project_id` (a renamed or deleted
/// project, a workspace switch). It must never widen a non-team search away
/// from a project the read scope just confirmed exists and is accessible
/// (init, the `X-ContextStream-Project-Id` header or the folder mapping): that
/// failure is transient (an index rebuild after a deploy or a newly linked
/// project), and widening shows another project's files as if they were in
/// this checkout (#180).
fn can_retry_broader_scope_after_project_failures(
    requested_mode: SearchMode,
    query: &str,
    explicit_project_id: Option<Uuid>,
    confirmed_project_id: Option<Uuid>,
    candidate_project_ids: &[Option<Uuid>],
    explicit_workspace_id: Option<Uuid>,
    base_workspace_id: Option<Uuid>,
) -> bool {
    if explicit_project_id.is_some() {
        return false;
    }
    let confirmed_project_failed = confirmed_project_id
        .is_some_and(|confirmed| candidate_project_ids.contains(&Some(confirmed)));
    if confirmed_project_failed
        && !should_allow_workspace_scope_fallback(requested_mode, query, true)
    {
        return false;
    }
    !candidate_project_ids.contains(&None)
        || (explicit_workspace_id.is_none() && base_workspace_id.is_some())
}

/// Project that produced a result row, when the API reports one (top-level
/// `project_id`, or `metadata.project_id`).
fn result_row_project_id(item: &mcp_types::api::SearchResult) -> Option<&str> {
    item.project_id
        .as_deref()
        .or_else(|| {
            item.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("project_id"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|project_id| !project_id.is_empty())
}

/// Label for a result row of a search that left the expected project scope:
/// rows from another project name it, and rows the API did not attribute say
/// so, so the agent never takes them for files in the current checkout.
fn widened_scope_row_label(
    item: &mcp_types::api::SearchResult,
    expected_project_id: Option<Uuid>,
) -> Option<String> {
    match result_row_project_id(item) {
        Some(row_project) => {
            let label = truncate_json_string(row_project, 64);
            match expected_project_id {
                // No current project: every row just names its own.
                None => Some(format!("[project {label}]")),
                Some(expected) if row_project.eq_ignore_ascii_case(&expected.to_string()) => None,
                Some(_) => Some(format!("[other project {label}]")),
            }
        }
        None => Some("[project not reported]".to_string()),
    }
}

/// Insert a widened-scope label at the end of a rendered row's first line.
fn label_widened_scope_row(line: String, label: Option<&str>) -> String {
    let Some(label) = label else {
        return line;
    };
    match line.find('\n') {
        Some(end) => format!("{} {}{}", &line[..end], label, &line[end..]),
        None => format!("{} {}", line, label),
    }
}

/// Always-rendered notice for a search that ran outside the project the
/// session resolved. `None` when the search stayed in that project, or when no
/// project was resolved (a plain workspace search).
/// A local search from a folder linked to no project ran across the whole
/// workspace: say so, and how to link the folder (#284).
fn unlinked_folder_notice(
    local_files_allowed: bool,
    expected_project_id: Option<Uuid>,
    resolved_project_id: Option<Uuid>,
) -> Option<&'static str> {
    (local_files_allowed && expected_project_id.is_none() && resolved_project_id.is_none()).then_some(
        "[NO_PROJECT] This folder is not linked to a ContextStream project, so this search covered every project in the workspace; each row names its project. Run `contextstream-mcp setup` in this folder to link it, or pass project_id.",
    )
}

/// A hosted search from a session with no project ran across the whole
/// workspace. An agent in a checkout that searched before `init` took other
/// projects' rows for its own (2026-12-03): say so, and name the call that
/// sets the checkout's project. A search that asked for several projects
/// (team mode, another workspace) is not told.
fn hosted_no_project_notice(
    local_files_allowed: bool,
    expected_project_id: Option<Uuid>,
    resolved_project_id: Option<Uuid>,
    asked_across_projects: bool,
) -> Option<&'static str> {
    (!local_files_allowed
        && !asked_across_projects
        && expected_project_id.is_none()
        && resolved_project_id.is_none())
    .then_some(
        "[NO_PROJECT] No project is set for this session, so this search covered every project in the workspace; each row names its project. In a code checkout, call init(folder_path=\"<the checkout's path>\") once and search again: it sets the checkout's project for every later call. To search one project without that, pass project_id.",
    )
}

fn widened_scope_notice(
    expected_project_id: Option<Uuid>,
    resolved_project_id: Option<Uuid>,
    requested_mode: SearchMode,
) -> Option<String> {
    let expected = expected_project_id?;
    if resolved_project_id == Some(expected) {
        return None;
    }
    let (ran_in, why) = match (requested_mode, resolved_project_id) {
        (SearchMode::Team, Some(other)) => (
            format!("in project `{}`", other),
            "team search checks other projects",
        ),
        (SearchMode::Team, None) => (
            "at workspace scope".to_string(),
            "team search checks other projects",
        ),
        (_, Some(other)) => (
            format!("in project `{}`", other),
            "the current project had no matches",
        ),
        (_, None) => (
            "at workspace scope".to_string(),
            "the project-scoped search could not be used",
        ),
    };
    Some(format!(
        "[SCOPE_WIDENED] This search ran {} instead of the current project `{}` ({}). Rows from another project are labelled; do not treat them as files in this checkout. Pass project_id to search only the current project.",
        ran_in, expected, why
    ))
}

struct ScopeReliabilityInputs {
    scope_invalid: bool,
    health_scope_match: bool,
    health_freshness: Option<&'static str>,
    drift_detected: bool,
    scope_widened: bool,
    resolved_project_id: Option<Uuid>,
    canonical_index_ready: bool,
}

/// `(scope_match, reason)` for the structured `scope_reliability` field.
///
/// `scope_mismatch_reindexing` is reserved for a resolved project whose index
/// really does not match. A search that left the session's project reports
/// `workspace_scope` / `other_project_scope`, and a project whose canonical
/// index the API reports ready, but whose exact checkout the caller cannot
/// attest (the hosted gateway has no local checkout to read), is not a scope
/// mismatch (#180).
fn scope_reliability_reason(inputs: ScopeReliabilityInputs) -> (bool, &'static str) {
    if inputs.scope_invalid {
        return (inputs.health_scope_match, "scope_invalid");
    }
    if inputs.scope_widened {
        let reason = if inputs.resolved_project_id.is_some() {
            "other_project_scope"
        } else {
            "workspace_scope"
        };
        return (false, reason);
    }
    if !inputs.health_scope_match {
        let checkout_unattested = inputs.resolved_project_id.is_some()
            && inputs.canonical_index_ready
            && inputs.health_freshness == Some("missing");
        if checkout_unattested {
            return (true, "checkout_not_attested");
        }
        return (false, "scope_mismatch_reindexing");
    }
    if inputs.drift_detected {
        return (true, "drift");
    }
    (true, "ok")
}

/// Whether the search response itself reports the searched project's
/// canonical index as ready.
fn search_result_reports_canonical_ready(result: &SearchResponse) -> bool {
    result
        .project_index_state
        .as_deref()
        .is_some_and(|state| state.eq_ignore_ascii_case("ready"))
}

fn push_unique_project_candidate(candidates: &mut Vec<Option<Uuid>>, candidate: Option<Uuid>) {
    if !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
}

/// Words that ask for a saved skill wherever they appear. Matched as whole
/// words, so "sop" inside "isopod" or "desoplate" never counts.
const SKILL_QUERY_WORDS: &[&str] = &["skill", "skills", "checklist", "checklists", "sop", "sops"];

/// Words that put "workflow" in CI or YAML, where it names a pipeline file
/// (`.github/workflows/ci.yml`, a Depot workflow), not a reusable skill.
const CI_WORKFLOW_CONTEXT_WORDS: &[&str] = &[
    "ci",
    "cd",
    "yaml",
    "yml",
    "actions",
    "github",
    "gitlab",
    "depot",
    "pipeline",
    "pipelines",
    "job",
    "jobs",
    "runner",
    "runners",
    "cron",
    "dispatch",
];

/// Words that put "workflow" in code, such as the coach `workflow` tools, where
/// the query is looking for source rather than a skill.
const CODE_WORKFLOW_CONTEXT_WORDS: &[&str] = &[
    "tool",
    "tools",
    "handler",
    "function",
    "fn",
    "struct",
    "impl",
    "class",
    "module",
    "schema",
    "implemented",
    "defined",
    "file",
    "src",
    "crate",
    "crates",
];

/// The query's words, lowercased and split on whitespace and punctuation. An
/// identifier such as `workflow_id` or a path such as `.github/workflows` stays
/// one word, so it never matches a bare keyword.
fn query_words(lower: &str) -> Vec<&str> {
    lower
        .split(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    ',' | ';'
                        | ':'
                        | '?'
                        | '!'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '"'
                        | '\''
                        | '`'
                )
        })
        .map(|word| word.trim_end_matches('.'))
        .filter(|word| !word.is_empty())
        .collect()
}

/// Check if the query asks for a reusable workflow or skill, so search adds
/// matching skills. Keywords match whole words only; "workflow" counts only
/// outside CI, YAML and code contexts.
fn is_skill_query(query: &str) -> bool {
    let lower = query.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    let words = query_words(&lower);
    let has_word = |list: &[&str]| words.iter().any(|word| list.contains(word));

    let mentions_ci_or_yaml = has_word(CI_WORKFLOW_CONTEXT_WORDS)
        || words.iter().any(|word| {
            word.ends_with(".yml") || word.ends_with(".yaml") || word.contains(".github")
        });
    let mentions_code = has_word(CODE_WORKFLOW_CONTEXT_WORDS)
        || words
            .iter()
            .any(|word| word.contains('/') || word.ends_with(".rs") || word.ends_with(".ts"));
    let asks_for_workflow = words
        .iter()
        .any(|word| matches!(*word, "workflow" | "workflows"))
        && !mentions_ci_or_yaml
        && !mentions_code;

    let has_skill_keyword = has_word(SKILL_QUERY_WORDS)
        || asks_for_workflow
        || lower.contains("standard operating procedure");

    let has_howto_workflow_intent = (lower.starts_with("how do i")
        || lower.starts_with("how to")
        || lower.contains("best way to")
        || lower.contains("recommended way to"))
        && [
            "deploy", "release", "rollback", "incident", "onboard", "triage", "migrate", "review",
            "test",
        ]
        .iter()
        .any(|term| words.iter().any(|word| word.starts_with(term)));

    has_skill_keyword || has_howto_workflow_intent
}

fn skill_score_threshold(query: &str) -> f64 {
    let lower = query.to_ascii_lowercase();
    if lower.contains("production")
        || lower.contains("incident")
        || lower.contains("rollback")
        || lower.contains("critical")
    {
        return 0.5;
    }
    if lower.contains("checklist") || lower.contains("workflow") || lower.contains("skill") {
        return 0.55;
    }
    0.65
}

fn score_confidence_band(score: Option<f64>) -> &'static str {
    match score {
        Some(s) if s >= 0.85 => "high",
        Some(s) if s >= 0.6 => "medium",
        Some(_) => "low",
        None => "unknown",
    }
}

/// What the server's check of a row against the query found, read from the
/// two fields it sends. The ranked lanes (keyword, hybrid) label every row:
/// `literal_match` names what holds the text and `literal_verified` is true,
/// or `literal_match` is "none" and `literal_verified` false when the row does
/// not hold it. The pattern lane sends `literal_verified` alone, false for a
/// row it did not check against the regex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowCheck {
    /// Checked: the row holds the text (or matches the pattern).
    Holds,
    /// Checked: the row does not hold the text.
    Lacks,
    /// Not checked against the query.
    Unchecked,
    /// The server said nothing.
    Unknown,
}

pub(crate) fn row_check(metadata: Option<&Value>) -> RowCheck {
    let label = metadata
        .and_then(|metadata| metadata.get("literal_match"))
        .and_then(Value::as_str);
    let verified = metadata
        .and_then(|metadata| metadata.get("literal_verified"))
        .and_then(Value::as_bool);
    match (label, verified) {
        (Some("none"), _) => RowCheck::Lacks,
        (Some(_), _) | (None, Some(true)) => RowCheck::Holds,
        (None, Some(false)) => RowCheck::Unchecked,
        (None, None) => RowCheck::Unknown,
    }
}

/// Whether the server returned this row without checking it against the
/// query (`literal_verified: false` with no `literal_match` label). Its
/// pattern lane can't run a regex with `\b`, `\s`, `\w`, `\d`, `.*`, `|` or
/// `(?`, so it returns rows that share words with the pattern and marks them
/// (#364). A row labelled `none` was checked: it does not hold the text.
fn row_is_regex_unchecked(item: &mcp_types::api::SearchResult) -> bool {
    row_check(item.metadata.as_ref()) == RowCheck::Unchecked
}

/// Whether the server checked this row and found it does not hold the text.
fn row_lacks_text(item: &mcp_types::api::SearchResult) -> bool {
    row_check(item.metadata.as_ref()) == RowCheck::Lacks
}

/// The mark of a row the server checked and found without the query's text.
const LACKS_TEXT_ROW_LABEL: &str = "[does not hold the query text]";

/// How many rows of a page the server did not check against the regex.
fn regex_unchecked_rows(results: &[mcp_types::api::SearchResult]) -> usize {
    results
        .iter()
        .filter(|item| row_is_regex_unchecked(item))
        .count()
}

/// The mark on a row the server did not check against the regex.
const REGEX_UNCHECKED_ROW_LABEL: &str = "[related, not checked against the regex]";

/// The mark of a row the server did not check, in a search that is not a
/// pattern.
const UNCHECKED_ROW_LABEL: &str = "[not checked against the query]";

/// The header of a page with rows the server did not check against the regex:
/// those are related rows, not results, and a pattern without the regex
/// features the server can't run is checked exactly (#364).
fn regex_unchecked_header(
    checked: usize,
    unchecked: usize,
    query: &str,
    mode: &str,
    timing: &str,
) -> String {
    let related = format!(
        "{unchecked} related row{}",
        if unchecked == 1 { "" } else { "s" }
    );
    let lead = if checked == 0 {
        format!("\u{1f50d} No checked matches for \"{query}\" ({mode} search{timing}): {related} below.")
    } else {
        format!(
            "\u{1f50d} {checked} checked match{} and {related} for \"{query}\" ({mode} search{timing}).",
            if checked == 1 { "" } else { "es" }
        )
    };
    format!(
        "{lead} The server can't run this regex, so it did not check the related rows (marked) against it: they may not match, and lines that do match may be missing. Without `\\b`, `\\s`, `\\w`, `\\d`, `.*`, `|` or `(?`, a pattern is checked exactly.\n\n"
    )
}

/// A row's confidence band. When the server checked the row literally
/// (`metadata.literal_match`), that check decides: a row that does not contain
/// the query is never more than "low", whatever its score, and a row that
/// contains it exactly is "high". A row the server did not check against the
/// query's regex is never more than "low" either. Otherwise the score decides.
fn result_confidence_band(item: Option<&mcp_types::api::SearchResult>) -> &'static str {
    let Some(item) = item else {
        return "unknown";
    };
    if row_is_regex_unchecked(item) {
        return match score_confidence_band(item.score) {
            "unknown" => "unknown",
            _ => "low",
        };
    }
    let literal = item
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("literal_match"))
        .and_then(Value::as_str);
    match literal {
        Some("exact") => "high",
        Some("ignoring_case" | "fragment" | "path") => match score_confidence_band(item.score) {
            "high" => "medium",
            band => band,
        },
        Some("none") => match score_confidence_band(item.score) {
            "unknown" => "unknown",
            _ => "low",
        },
        _ => score_confidence_band(item.score),
    }
}

/// The server's literal account, as one line for the agent (`[LITERAL] ...`).
/// Rows a ranked search scored at 0% are noise, not results (#289): drop
/// them and count only the rows kept. An exact literal hit stays whatever its
/// score.
fn drop_zero_score_rows(response: &mut SearchResponse, executed_mode: SearchMode) -> usize {
    if !matches!(executed_mode, SearchMode::Semantic | SearchMode::Hybrid) {
        return 0;
    }
    let before = response.results.len();
    response.results.retain(|item| {
        let exact = item
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("literal_match"))
            .and_then(Value::as_str)
            == Some("exact");
        exact
            || item
                .score
                .is_none_or(|score| (score * 100.0).round() >= 1.0)
    });
    let dropped = before - response.results.len();
    if dropped > 0 {
        if let Some(total) = response.total.as_mut() {
            *total = (*total - dropped as i64).max(response.results.len() as i64);
        }
    }
    dropped
}

/// Whether the rows' shown percentages never rise down the list. A rerank can
/// put a lower-scored row first; then no percentage is shown rather than one
/// that contradicts the order (#289).
fn scores_follow_order(rows: &[&mcp_types::api::SearchResult]) -> bool {
    let shown: Vec<i64> = rows
        .iter()
        .filter_map(|row| row.score)
        .map(|score| (score * 100.0).round() as i64)
        .collect();
    shown.windows(2).all(|pair| pair[0] >= pair[1])
}

/// What an empty page past the last result says (#460). The header counts
/// every match, so an offset at or past that count gets where the last page
/// starts, not advice to change the output format.
fn search_page_past_end_note(offset: i64, total: i64, limit: Option<i64>) -> Option<String> {
    if total <= 0 || offset < total {
        return None;
    }
    let last_page = limit
        .filter(|limit| *limit > 0)
        .map(|limit| {
            format!(
                " The last page of {limit} starts at offset={}.",
                (total - 1) / limit * limit
            )
        })
        .unwrap_or_default();
    Some(format!(
        "Offset {offset} is past the end of the {total} results; pass an offset below {total}.{last_page}\n"
    ))
}

/// The page footer: which rows a later page holds, not only how many (#460).
fn search_page_shown_line(offset: i64, shown: i64, total: i64) -> String {
    if offset > 0 && shown > 0 {
        format!(
            "Showing {}\u{2013}{} of {total}.",
            offset + 1,
            offset + shown
        )
    } else {
        format!("Showing {shown} of {total}.")
    }
}

#[cfg(test)]
mod score_display_tests {
    use super::*;

    fn row(path: &str, score: f64) -> mcp_types::api::SearchResult {
        mcp_types::api::SearchResult {
            file_path: Some(path.to_string()),
            score: Some(score),
            ..Default::default()
        }
    }

    #[test]
    fn zero_percent_rows_are_not_results() {
        let mut exact = row("b.rs", 0.0);
        exact.metadata = Some(serde_json::json!({"literal_match": "exact"}));
        let mut response = SearchResponse {
            results: vec![
                row("a.rs", 0.96),
                row("CLAUDE.md", 0.004),
                exact,
                row("c.rs", 0.06),
            ],
            total: Some(4),
            ..Default::default()
        };
        assert_eq!(drop_zero_score_rows(&mut response, SearchMode::Keyword), 0);
        assert_eq!(drop_zero_score_rows(&mut response, SearchMode::Semantic), 1);
        let paths: Vec<_> = response
            .results
            .iter()
            .filter_map(|r| r.file_path.as_deref())
            .collect();
        assert_eq!(paths, ["a.rs", "b.rs", "c.rs"]);
        assert_eq!(response.total, Some(3));
    }

    #[test]
    fn a_percentage_is_shown_only_when_it_follows_the_order() {
        let (a, b, c) = (row("a", 1.0), row("b", 0.96), row("c", 0.22));
        assert!(scores_follow_order(&[&a, &b, &c]));
        assert!(!scores_follow_order(&[&a, &c, &b]));
    }
}

fn literal_match_banner(result: &SearchResponse) -> Option<String> {
    let statement = result
        .literal_match
        .as_ref()?
        .get("statement")?
        .as_str()?
        .trim();
    (!statement.is_empty()).then(|| format!("[LITERAL] {statement}"))
}

/// An exhaustive page the server built as a literal scan: its rows are
/// verified, in path then line order, so client-side reranking must not
/// reorder or demote them.
fn server_literal_page(result: &SearchResponse, executed_mode: SearchMode) -> bool {
    matches!(executed_mode, SearchMode::Exhaustive) && result.literal_match.is_some()
}

/// The keyword path's caveat for an identifier lookup that may not have
/// read every file. A completed literal check makes it false, so it is then
/// left out.
const BOUNDED_IDENTIFIER_NOTE: &str =
    "Bounded identifier lookup; use exhaustive for complete coverage.";

/// Whether the server's literal check read every indexed file.
fn literal_check_complete(result: &SearchResponse) -> bool {
    result
        .literal_match
        .as_ref()
        .and_then(|summary| summary.get("complete"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Whether a search answer may be replayed from the warm cache (#463). An
/// answer with no rows, or one the server marks as partial (the index is not
/// ready, the literal scan is incomplete), changes as soon as indexing moves
/// on; a replay repeated it for the cache's whole 30 s.
fn search_answer_is_cacheable(result: &SearchResponse) -> bool {
    let has_rows = !result.results.is_empty() || !result.paths.is_empty();
    let index_ready = result
        .project_index_state
        .as_deref()
        .is_none_or(|state| state.trim().eq_ignore_ascii_case("ready"));
    let literal_partial = result
        .literal_match
        .as_ref()
        .and_then(|summary| summary.get("complete"))
        .and_then(Value::as_bool)
        == Some(false);
    // A degraded answer (a fallback ranking) is not kept for a repeat.
    has_rows && index_ready && !literal_partial && result.degraded != Some(true)
}

/// Whether the server's literal check read every indexed file and found the
/// text in none of them: an answer, not a weak ranking.
fn literal_check_found_nothing(result: &SearchResponse) -> bool {
    literal_check_complete(result)
        && result
            .literal_match
            .as_ref()
            .and_then(|summary| summary.get("found"))
            .and_then(Value::as_bool)
            == Some(false)
}

/// What an empty exhaustive page says after its `[LITERAL]` line, in place of
/// the ranking-miss advice ("did not meet the relevance threshold, rephrase"):
/// the page is a grep over the indexed commit, so an empty one is an answer,
/// not a weak ranking.
fn literal_empty_page_message(result: &SearchResponse) -> Option<&'static str> {
    let summary = result.literal_match.as_ref()?;
    if summary.get("complete").and_then(Value::as_bool) != Some(true) {
        Some("Literal check is incomplete; absence has not been established. Check project(action=\"index_status\") and retry.\n")
    } else {
        match summary.get("found").and_then(Value::as_bool) {
            Some(true) => {
                Some("No rows on this page; the [LITERAL] line counts the matching lines.\n")
            }
            Some(false) => Some("No literal matches.\n"),
            // A complete scan that does not say what it found states no
            // absence: the ordinary miss is said instead.
            None => None,
        }
    }
}

fn is_doc_lookup_query(query: &str) -> bool {
    let lower = query.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }

    // If the query clearly targets source files/symbols, treat it as code search.
    if lower.contains(".rs")
        || lower.contains(".ts")
        || lower.contains(".js")
        || lower.contains("src/")
        || lower.contains("crates/")
        || lower.contains("function ")
        || lower.contains("class ")
    {
        return false;
    }

    let has_doc_term = DOC_QUERY_KEYWORDS.iter().any(|kw| lower.contains(kw));
    if !has_doc_term {
        return false;
    }

    let has_lookup_verb = DOC_LOOKUP_VERBS.iter().any(|kw| lower.contains(kw));
    has_lookup_verb || lower.starts_with("docs ") || lower.starts_with("doc ")
}

fn prefers_hybrid_for_code_location_query(query: &str) -> bool {
    let lower = query.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }

    let has_question_shape = lower.starts_with("where ")
        || lower.starts_with("which ")
        || lower.starts_with("what ")
        || lower.starts_with("how ")
        || lower.ends_with('?');
    if !has_question_shape {
        return false;
    }

    let has_location_intent = lower.contains("where")
        || lower.contains("which file")
        || lower.contains("what file")
        || lower.contains("implemented")
        || lower.contains("defined")
        || lower.contains("contains")
        || lower.contains("located");
    let has_code_terms = [
        "file",
        "path",
        "function",
        "handler",
        "component",
        "module",
        "css",
        "class",
        "symbol",
        "rust",
        "typescript",
        "tsx",
        " api",
    ]
    .iter()
    .any(|term| lower.contains(term));
    let has_bugfix_terms = ["bug", "fix", "fixed", "issue", "regression", "broken"]
        .iter()
        .any(|term| lower.contains(term));

    has_code_terms && (has_location_intent || has_bugfix_terms)
}

/// Whether `query` is a bare identifier in the API's refactor rule: trimmed,
/// an ASCII letter or `_`, then ASCII letters, digits or `_`, of any length
/// (`x`, `save`, `lock_key`, `lockKey`; not `123`). This is the bare-
/// identifier part of the rule only: the API also keeps `$name`,
/// `module.member` and `Type::member` on its refactor lane as symbols, and
/// those are not in scope for line rows and the larger first page here. A
/// refactor search the caller named uses it; a mode the tool chose keeps
/// `is_identifier_query`, a stricter guess at what text names a symbol.
fn is_api_bare_identifier(query: &str) -> bool {
    let mut chars = query.trim().chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Recommend a mode from query heuristics (aligned with API behavior).
/// Note: `Crawl` mode is intentionally excluded — it is explicit-only and
/// never auto-selected by the recommender.
fn recommend_search_mode(query: &str, default_mode: Option<&str>) -> (SearchMode, &'static str) {
    let trimmed = query.trim();
    let resolved_default = default_mode
        .map(SearchMode::from_str)
        .unwrap_or(SearchMode::Hybrid);
    let crawl_is_default = matches!(resolved_default, SearchMode::Crawl);

    if trimmed.is_empty() {
        return (
            resolved_default,
            "Defaulted to fallback mode for broad discovery.",
        );
    }

    let lower = trimmed.to_lowercase();
    let _word_count = trimmed.split_whitespace().count();

    // ── Hard overrides: these modes have specific structural intent that
    // crawl cannot replace, so they always win regardless of default. ────

    if is_team_query(&lower) {
        return (SearchMode::Team, "Detected team/cross-project intent.");
    }

    if is_all_matches_query(&lower) {
        return (
            SearchMode::Exhaustive,
            "Detected all-occurrences intent; exhaustive mode is complete.",
        );
    }

    if classify_query(trimmed).is_pattern() {
        return (SearchMode::Pattern, "Detected glob/regex pattern.");
    }

    // ── When crawl is the configured default, it subsumes keyword, semantic,
    // hybrid, and refactor — its 3× candidate pool + graph enrichment covers
    // all of these with better recall. Only fall through to heuristics when
    // the default is NOT crawl. ──────────────────────────────────────────────

    if crawl_is_default {
        return (
            SearchMode::Crawl,
            "Workspace default_search_mode is crawl; using deep multi-modal search.",
        );
    }

    // ── Soft heuristics: only apply when crawl is NOT the default ───────

    if quoted_literal(trimmed).is_some() {
        return (SearchMode::Keyword, "Detected quoted exact-match query.");
    }

    if looks_like_symbol_anchor_query(trimmed) {
        return (
            SearchMode::Keyword,
            "Detected symbol-heavy code syntax query; using keyword mode for strict first-pass matching.",
        );
    }

    if is_identifier_query(trimmed) {
        return (
            SearchMode::Keyword,
            "Detected identifier-like query; using keyword mode for precise symbol matching.",
        );
    }

    if classify_query(trimmed) == QueryKind::Symbol {
        return (
            SearchMode::Keyword,
            "Detected a name written with separators (a key, a header, a path); keyword finds the exact text.",
        );
    }

    // The callers question the code graph answers (search_structure.rs):
    // when the ordinary search answers it (the graph cannot serve or has no
    // answer, and in the rows below a graph answer), keyword ranks the lines
    // that hold the name; hybrid ranked the callers lower. Only a callers
    // question: one of what a change breaks, which the graph may be asked
    // too, keeps its mode.
    if crate::domains::search_structure::structure_question(trimmed).is_some()
        && crate::domains::search_structure::asks_callers(trimmed)
    {
        return (
            SearchMode::Keyword,
            "Detected a callers question about a function written as code; keyword ranks the lines that call it.",
        );
    }

    if prefers_hybrid_for_code_location_query(trimmed) {
        return (
            SearchMode::Hybrid,
            "Detected code-location/bugfix question; hybrid balances semantic + exact code retrieval.",
        );
    }

    // The first word, not its first letters: `island` is no question.
    let first_word = lower.split_whitespace().next().unwrap_or_default();
    let starts_with_question = QUESTION_WORDS.contains(&first_word);
    if starts_with_question || trimmed.ends_with('?') {
        if contains_code_identifiers(trimmed) || contains_ui_component_terms(&lower) {
            return (
                SearchMode::Hybrid,
                "Detected natural-language query with code identifiers; hybrid balances semantic + keyword.",
            );
        }
        return (
            SearchMode::Semantic,
            "Detected natural-language query; semantic mode is a better fit.",
        );
    }

    if _word_count >= 4 {
        if contains_code_identifiers(trimmed) || contains_ui_component_terms(&lower) {
            return (
                SearchMode::Hybrid,
                "Detected multi-word query with code/UI terms; hybrid balances semantic + keyword.",
            );
        }
        return (
            SearchMode::Hybrid,
            "Detected multi-word query; hybrid mode balances semantic understanding with keyword matching.",
        );
    }

    (
        resolved_default,
        "No specific intent detected; used default fallback mode.",
    )
}

/// Suggest output format for token-efficient responses.
/// For a mode the caller named (the tests' entry point).
#[cfg(test)]
fn suggest_output_format(query: &str, mode: SearchMode) -> Option<&'static str> {
    suggest_output_format_for(query, mode, true)
}

/// [`suggest_output_format`] for a mode the caller named (`explicit`) or one
/// the tool chose (auto, or a workspace or project default). Only a named
/// refactor takes the API's bare-identifier rule; a chosen one keeps the
/// request it had before (line rows only for what `is_identifier_query`
/// calls an identifier).
fn suggest_output_format_for(
    query: &str,
    mode: SearchMode,
    explicit: bool,
) -> Option<&'static str> {
    let lower = query.trim().to_lowercase();
    if is_count_query(&lower) {
        return Some("count");
    }

    // Refactor: the API's own lane takes a bare identifier, and its usages
    // are asked for as `minimal` rows (each carries its line), so the answer
    // reads like grep (see `exact_text_line_rows`). Anything else the API
    // sends to a ranked search, which keeps the request it had.
    if mode == SearchMode::Refactor && explicit {
        // A name with no words (`_`) has no written form the tool can verify
        // a usage of, so it gets no line rows.
        if is_api_bare_identifier(query) && !identifier_words(query.trim()).is_empty() {
            return Some("minimal");
        }
        return is_identifier_query(query).then_some("paths");
    }

    if is_identifier_query(query) {
        return match mode {
            SearchMode::Refactor => Some("paths"),
            // Exhaustive promises every matching line with its true line
            // number; "paths" made the API answer one bare path per file
            // (#382). The API's "minimal" rows are small and carry each
            // line's place and text (its first 100 characters).
            SearchMode::Exhaustive => Some("minimal"),
            SearchMode::Keyword => Some("full"),
            _ => None,
        };
    }

    None
}

/// For a mode the caller named (the tests' entry point).
#[cfg(test)]
fn resolve_output_preferences(
    input: &SearchInput,
    requested_mode: SearchMode,
) -> (Option<String>, Option<bool>) {
    resolve_output_preferences_for(input, requested_mode, true)
}

/// [`resolve_output_preferences`] for a mode the caller named (`explicit`)
/// or one the tool chose; see [`suggest_output_format_for`].
fn resolve_output_preferences_for(
    input: &SearchInput,
    requested_mode: SearchMode,
    explicit: bool,
) -> (Option<String>, Option<bool>) {
    let explicit_output = input.output_format.clone();
    let explicit_full = explicit_output
        .as_deref()
        .map(|value| value.eq_ignore_ascii_case("full"))
        .unwrap_or(false);

    // Refactor and Exhaustive return one row per match-site across the entire
    // codebase — emitting full content per row blows past the MCP response
    // ceiling (200k chars) on any broadly-used symbol like `ApiError`. For
    // those modes default to compact rows (refactor: paths; exhaustive: path:line)
    // and only honor an explicit caller opt-in for full content.
    // Other modes (semantic, hybrid, keyword, pattern) keep the snippet default
    // because their result count is naturally bounded.
    let mode_defaults_to_content = !matches!(
        requested_mode,
        SearchMode::Refactor | SearchMode::Exhaustive
    );
    let include_content = match input.include_content {
        Some(value) => Some(value),
        // An explicit compact format is itself a content preference. Without
        // this branch, count/paths/minimal silently inherited the full-row
        // default for hybrid/semantic/keyword and were rewritten to `full`.
        None if explicit_output.is_some() => Some(explicit_full),
        None if mode_defaults_to_content => Some(true),
        None => Some(false),
    };

    let output_format = if include_content.unwrap_or(false) {
        Some("full".to_string())
    } else {
        explicit_output.or_else(|| {
            suggest_output_format_for(&input.query, requested_mode, explicit)
                .map(|value| value.to_string())
        })
    };

    (output_format, include_content)
}

/// How many rows an exact-text answer asks for when the caller names no
/// limit and no `search_limit` was chosen (see [`search_limit_chosen`]; a
/// chosen one wins, larger or smaller).
/// Sets of a symbol's lines are usually small (tens of lines), and a first
/// page of the default 10 made the caller page or grep for the rest. It is
/// also the most the line for the rest asks for: one answer carries 50.
/// 50 rows fit the text's row budget (13,000 characters by default,
/// see `search_text_row_budget`) at the row bound below: a row is its number,
/// a path of about 80 characters, two spaces and at most
/// `EXACT_LINE_TEXT_MAX_CHARS` of the line, about 210 characters, so 50 rows
/// take about 10,500; the structured half's rows (path, line, text) take
/// about 11,000 bytes of its 16,000.
const EXACT_TEXT_FIRST_PAGE_ROWS: i64 = 50;

/// Whether an answer lists exact-text rows as `git grep -n` prints them:
/// each row its file, its line number and the line itself. An exhaustive
/// search, and a refactor search of an identifier, whose caller named no
/// output format and did not ask for whole content. The API is asked for
/// `minimal` rows, whose `snippet` is the line; the answer's own format stays
/// unnamed, so `minimal` named by a caller keeps meaning the place of each
/// row and no more.
fn exact_text_line_rows(
    mode: SearchMode,
    input: &SearchInput,
    resolved_output_format: Option<&str>,
) -> bool {
    let asks_minimal = resolved_output_format.is_some_and(|f| f.eq_ignore_ascii_case("minimal"));
    let mode_fits = match mode {
        // The API answers exhaustive in `minimal` rows when no format is sent.
        SearchMode::Exhaustive => resolved_output_format.is_none() || asks_minimal,
        SearchMode::Refactor => asks_minimal,
        _ => false,
    };
    mode_fits && input.output_format.is_none() && input.include_content != Some(true)
}

/// Whether the rows of an exact-text answer are lines whose text is the line
/// at their number. The API's `minimal` row carries no metadata, so the
/// answer says it: an exhaustive answer built by the literal scan carries
/// `literal_match` and a `fallback_reason` that names the scan
/// (`exact_literal`, `exact_literal_ignoring_case`, `literal_fragment`,
/// maybe followed by `+…`); one the API answered on its pattern path (a
/// one-token regex or glob) carries neither, and its rows' text is a window
/// that starts above the line. A refactor search of a plain identifier stays
/// on the API's own lane, whose rows are each one usage line; one the API
/// sent elsewhere carries `literal_match` (keyword, hybrid) or is not a
/// plain identifier.
fn exact_rows_are_scanned_lines(
    result: &SearchResponse,
    executed_mode: SearchMode,
    query: &str,
) -> bool {
    match executed_mode {
        SearchMode::Exhaustive => {
            result.literal_match.is_some()
                && result
                    .fallback_reason
                    .as_deref()
                    .and_then(|reason| reason.split('+').next())
                    .is_some_and(|reason| {
                        matches!(
                            reason.trim(),
                            "exact_literal" | "exact_literal_ignoring_case" | "literal_fragment"
                        )
                    })
        }
        SearchMode::Refactor => result.literal_match.is_none() && is_api_bare_identifier(query),
        _ => false,
    }
}

/// Where `line` holds the literal text an exhaustive answer matched, as a
/// byte range of `line`: as written, or ignoring case only when the answer
/// says the match ignored case (each character lowered on its own). `None`
/// when it does not hold it; an empty text verifies nothing.
fn exhaustive_match_at(line: &str, text: &str, ignoring_case: bool) -> Option<(usize, usize)> {
    if text.is_empty() {
        return None;
    }
    if !ignoring_case {
        return line.find(text).map(|at| (at, at + text.len()));
    }
    // The lowered line, and for each of its bytes the character of `line`
    // it came from.
    let mut lowered = String::new();
    let mut origin: Vec<(usize, usize)> = Vec::new();
    for (at, ch) in line.char_indices() {
        for lower in ch.to_lowercase() {
            origin.extend(std::iter::repeat_n(
                (at, at + ch.len_utf8()),
                lower.len_utf8(),
            ));
            lowered.push(lower);
        }
    }
    let needle: String = text.chars().flat_map(char::to_lowercase).collect();
    let found = lowered.find(&needle)?;
    Some((origin[found].0, origin[found + needle.len() - 1].1))
}

/// Whether `line` holds the literal text an exhaustive answer matched: as
/// written, or ignoring case only when the answer says the match ignored
/// case. An empty text verifies nothing.
fn exhaustive_line_holds_text(line: &str, text: &str, ignoring_case: bool) -> bool {
    if text.is_empty() {
        return false;
    }
    if ignoring_case {
        line.to_lowercase().contains(&text.to_lowercase())
    } else {
        line.contains(text)
    }
}

/// The words of an identifier, lowercase, as the API's refactor lane splits
/// them: at `_`, `-`, white space, `/`, `\`, `.` and `:`, before a capital
/// that follows a lowercase letter or a digit, and before the last capital
/// of a run that a lowercase letter follows (`HTTPServer` is `http`,
/// `server`).
fn identifier_words(identifier: &str) -> Vec<String> {
    let chars: Vec<char> = identifier.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (index, &ch) in chars.iter().enumerate() {
        if matches!(ch, '_' | '-' | ' ' | '/' | '\\' | '.' | ':') || ch.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let previous = index.checked_sub(1).map(|i| chars[i]);
        let next = chars.get(index + 1).copied();
        let after_lower_or_digit =
            previous.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        let after_upper = previous.is_some_and(|c| c.is_ascii_uppercase());
        let before_lower = next.is_some_and(|c| c.is_ascii_lowercase());
        if !current.is_empty()
            && ch.is_ascii_uppercase()
            && (after_lower_or_digit || (after_upper && before_lower))
        {
            words.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// The written forms the API's refactor lane looks for when it is given a
/// bare identifier: the name as given, its words joined by `_`, by `-` and by
/// nothing, in PascalCase and in camelCase, and the name with `_` and `-`
/// swapped. The case of a form matters only when the name is all capitals
/// (`MAX_SIZE`); otherwise the forms match ignoring case. A name with no
/// words (`_`) has no forms.
fn refactor_identifier_forms(identifier: &str) -> (Vec<String>, bool) {
    let name = identifier.trim();
    let words = identifier_words(name);
    if words.is_empty() {
        return (Vec::new(), false);
    }
    let case_sensitive = !name.chars().any(char::is_whitespace)
        && name.chars().any(|c| c.is_ascii_uppercase())
        && !name.chars().any(|c| c.is_ascii_lowercase());
    let pascal: String = words
        .iter()
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        })
        .collect();
    let camel = {
        let mut chars = pascal.chars();
        chars
            .next()
            .map(|first| first.to_ascii_lowercase().to_string() + chars.as_str())
            .unwrap_or_default()
    };
    let mut forms = vec![
        name.to_string(),
        words.join("_"),
        words.join("-"),
        words.join(""),
        pascal,
        camel,
        name.replace('_', "-"),
        name.replace('-', "_"),
    ];
    let key = |form: &String| {
        if case_sensitive {
            form.clone()
        } else {
            form.to_ascii_lowercase()
        }
    };
    let mut seen = HashSet::new();
    forms.retain(|form| !form.is_empty() && seen.insert(key(form)));
    (forms, case_sensitive)
}

/// Where `text` holds a usage of the bare identifier `name` as the API's
/// refactor lane matches one: one of its written forms
/// ([`refactor_identifier_forms`]) at identifier boundaries, so the
/// characters next to it are not letters, digits or `_` (`lock_key` and
/// `LockKey` hold `lockKey`; `lock.key`, `unlockKeyring` and prose do not).
/// Where the text was cut (`start_cut`, `end_cut`) the character past the
/// edge is unknown, so a form touching that edge is no usage: `lockKey` cut
/// out of `lockKeyring` does not count. The first such usage, as a byte
/// range of `text`; `None` when there is none.
fn refactor_usage_at(
    text: &str,
    name: &str,
    start_cut: bool,
    end_cut: bool,
) -> Option<(usize, usize)> {
    let (forms, case_sensitive) = refactor_identifier_forms(name);
    let word_char = |c: char| c.is_alphanumeric() || c == '_';
    forms
        .iter()
        .filter_map(|form| {
            let form = form.as_bytes();
            text.char_indices().find_map(|(start, _)| {
                let end = start + form.len();
                let candidate = text.as_bytes().get(start..end)?;
                let same = if case_sensitive {
                    candidate == form
                } else {
                    candidate.eq_ignore_ascii_case(form)
                };
                (same
                    && text.is_char_boundary(end)
                    && !(start == 0 && start_cut)
                    && !(end == text.len() && end_cut)
                    && !text[..start].chars().next_back().is_some_and(word_char)
                    && !text[end..].chars().next().is_some_and(word_char))
                .then_some((start, end))
            })
        })
        .min()
}

/// Whether a whole line holds a usage ([`refactor_usage_at`]; the tests'
/// entry point).
#[cfg(test)]
fn refactor_line_holds_usage(line: &str, name: &str) -> bool {
    refactor_usage_at(line, name, false, false).is_some()
}

/// The one line of text a row carries, as the API sent it: its visible part
/// (trimmed of indentation) and whether the API cut it before or after. A
/// `minimal` row's `snippet` is a line's first 100 characters followed by
/// `...` when the line is longer; a `content` line over 400 characters is
/// clipped around the match, with `…` on each cut side. A shorter text is
/// whole, whatever it ends with. `None` for no text or more than one line.
fn api_line_text(raw: &str, from_snippet: bool) -> Option<(String, bool, bool)> {
    let raw = raw.trim_end_matches(['\n', '\r']);
    if raw.contains('\n') {
        return None;
    }
    let count = raw.chars().count();
    let (mut text, mut start_cut, mut end_cut) = (raw, false, false);
    if from_snippet {
        if count > 100 {
            if let Some(rest) = text.strip_suffix("...") {
                text = rest;
                end_cut = true;
            }
        }
    } else if count > 400 {
        if let Some(rest) = text.strip_prefix('…') {
            text = rest;
            start_cut = true;
        }
        if let Some(rest) = text.strip_suffix('…') {
            text = rest;
            end_cut = true;
        }
    }
    let text = text.trim();
    (!text.is_empty()).then(|| (text.to_string(), start_cut, end_cut))
}

/// A line as a row shows it, with `…` on each side that was cut.
fn shown_line(text: &str, start_cut: bool, end_cut: bool) -> String {
    format!(
        "{}{text}{}",
        if start_cut { "…" } else { "" },
        if end_cut { "…" } else { "" }
    )
}

/// How the rows of an exact-text answer show their line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineRowDisplay {
    /// `minimal`, `paths`, `count`: places only.
    Places,
    /// No format named: the line, cut to [`EXACT_LINE_TEXT_MAX_CHARS`], as
    /// `snippet` (what the text shows).
    Bounded,
    /// `full` or `include_content`: the whole line up to
    /// [`LINE_ROW_TEXT_MOST_CHARS`], as `snippet` and as `content`.
    Full,
}

/// The most of a line a line row shows: with `full` or `include_content` a
/// verified line up to this long is shown whole, and a longer one as this
/// many characters around its match. A match wider than this (a literal
/// longer than it) leaves the row its place only, so no later cut for size
/// (the structured half keeps 700 characters of a text) can shorten a line
/// row's text.
const LINE_ROW_TEXT_MOST_CHARS: usize = 600;

/// The part of a verified line a row shows: the whole line when it fits
/// `bound` characters (or the match and a character on each side, when that
/// is wider), else a window of that many characters around the match at `at`
/// (a byte range of `line`). The window keeps at least one
/// character on each side of the match it cuts, and is not trimmed there,
/// so what stood next to the match stays visible. Returns the text and
/// whether its start and end are cut, the API's cuts included.
fn line_row_window(
    line: &str,
    at: (usize, usize),
    start_cut: bool,
    end_cut: bool,
    bound: usize,
) -> (String, bool, bool) {
    let chars: Vec<char> = line.chars().collect();
    let first = line[..at.0].chars().count();
    let width = line[at.0..at.1].chars().count();
    let max = bound.max(width + 2);
    if chars.len() <= max {
        return (line.to_string(), start_cut, end_cut);
    }
    let before = (max - width) / 2;
    let from = first.saturating_sub(before).min(chars.len() - max);
    let to = from + max;
    (
        chars[from..to].iter().collect(),
        start_cut || from > 0,
        end_cut || to < chars.len(),
    )
}

/// The one step every exhaustive and refactor answer goes through, whatever
/// format was asked and however the answer came about, before either half
/// is built (see the module doc). Its rows are the index's: none is added,
/// moved or removed here, and the total, counts, next offset and cursor stay
/// the API's. Each row keeps a text only when the tool verified, on the text
/// it will show, that it holds the query the way the mode matches it:
/// exhaustive, the literal text the answer matched (ignoring case only when
/// the answer says so); refactor, a usage of the identifier at identifier
/// boundaries in a written form the API's refactor lane builds. A cut text
/// is checked on its visible part, and a match touching a cut is no match.
/// The text is chosen once, here, for both halves, and checked again as it
/// will be shown: with content asked for (`full`, `include_content`) the
/// whole line up to [`LINE_ROW_TEXT_MOST_CHARS`], else up to
/// [`EXACT_LINE_TEXT_MAX_CHARS`]; a longer line is a window of that size
/// around the verified match ([`line_row_window`]). It is the row's
/// `snippet`, and its `content` too when the caller asked for content. No
/// other text of the row (`title`, `breadcrumb`, `metadata.snippet`) is kept.
/// Every other row is its place alone. Returns how many rows lost the text
/// the API sent because it did not verify.
fn settle_line_rows(
    result: &mut SearchResponse,
    executed_mode: SearchMode,
    query: &str,
    display: LineRowDisplay,
) -> usize {
    let scanned = exact_rows_are_scanned_lines(result, executed_mode, query);
    let literal = result.literal_match.as_ref();
    let literal_text = literal
        .and_then(|literal| literal.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let ignoring_case = literal
        .and_then(|literal| literal.get("case_sensitive"))
        .and_then(Value::as_bool)
        == Some(false);
    let match_at = |text: &str, start_cut: bool, end_cut: bool| match executed_mode {
        SearchMode::Exhaustive => exhaustive_match_at(text, &literal_text, ignoring_case),
        SearchMode::Refactor => refactor_usage_at(text, query, start_cut, end_cut),
        _ => None,
    };
    let mut cut = 0usize;
    for row in result
        .results
        .iter_mut()
        .filter(|row| !is_memory_result(row))
    {
        let content = row.content.take().filter(|text| !text.trim().is_empty());
        let snippet = row.snippet.take();
        row.title = None;
        row.breadcrumb = None;
        if let Some(Value::Object(metadata)) = row.metadata.as_mut() {
            metadata.remove("snippet");
            metadata.remove("content");
        }
        if !scanned || display == LineRowDisplay::Places {
            continue;
        }
        let had_text = content.is_some()
            || snippet
                .as_deref()
                .is_some_and(|snippet| !snippet.trim().is_empty());
        let sent = match (content, snippet) {
            (Some(content), _) => api_line_text(&content, false),
            (None, Some(snippet)) => api_line_text(&snippet, true),
            (None, None) => None,
        };
        let Some((text, start_cut, end_cut)) = sent else {
            // A text of more than one line is no line: its place, counted.
            if had_text {
                cut += 1;
            }
            continue;
        };
        let Some(at) = match_at(&text, start_cut, end_cut) else {
            cut += 1;
            continue;
        };
        // The one text both halves show, checked again as it is shown.
        let bound = if display == LineRowDisplay::Full {
            LINE_ROW_TEXT_MOST_CHARS
        } else {
            EXACT_LINE_TEXT_MAX_CHARS
        };
        let (window, start_cut, end_cut) = line_row_window(&text, at, start_cut, end_cut, bound);
        if window.chars().count() > LINE_ROW_TEXT_MOST_CHARS
            || match_at(&window, start_cut, end_cut).is_none()
        {
            cut += 1;
            continue;
        }
        let shown = shown_line(&window, start_cut, end_cut);
        if display == LineRowDisplay::Full {
            row.content = Some(shown.clone());
        }
        row.snippet = Some(shown);
    }
    cut
}

/// What the first line of an exact-text answer says of rows that show their
/// place only: `refused`, because the part of their line the index sends
/// does not hold the text; `unfit`, because the line alone does not fit the
/// answer's text.
fn exact_rows_cut_clause(refused: usize, unfit: usize) -> Option<String> {
    let rows = |n: usize| {
        if n == 1 {
            "1 row shows its place only".to_string()
        } else {
            format!("{n} rows show their place only")
        }
    };
    match (refused, unfit) {
        (0, 0) => None,
        (1, 0) => Some(format!(
            "{}: the part of its line the index sends does not hold the text.",
            rows(1)
        )),
        (n, 0) => Some(format!(
            "{}: the part of their lines the index sends does not hold the text.",
            rows(n)
        )),
        (0, 1) => Some(format!("{}: its line does not fit the answer.", rows(1))),
        (0, n) => Some(format!("{}: their lines do not fit the answer.", rows(n))),
        (refused, unfit) => Some(format!(
            "{}: for {refused} the part of the line the index sends does not hold the text, and {unfit} does not fit the answer.",
            rows(refused + unfit)
        )),
    }
}

/// Whether a search limit was chosen, not left to a default: set (by the
/// environment or a request-scoped override) to a value other than the one
/// setup writes into every client it configures. A limit a person set to
/// exactly setup's value cannot be told from it and counts as the default.
fn search_limit_chosen(config: &mcp_types::Config) -> bool {
    config.search_limit_configured
        && config.search_limit.to_string() != mcp_types::config::SETUP_SEARCH_LIMIT
}

fn resolve_search_limit(input: &SearchInput, configured_limit: usize) -> Option<i64> {
    let limit = input.limit.unwrap_or(configured_limit as i64);
    Some(limit.clamp(1, 100))
}

fn resolve_search_content_max_chars(input: &SearchInput, configured_max_chars: usize) -> i64 {
    input
        .content_max_chars
        .unwrap_or(configured_max_chars as i64)
        .clamp(50, 10_000)
}

fn resolve_search_context_lines(input: &SearchInput) -> Option<i64> {
    input.context_lines.map(|value| value.clamp(0, 10))
}

fn resolve_exact_match_boost(input: &SearchInput) -> Option<f64> {
    input.exact_match_boost.map(|value| value.clamp(1.0, 10.0))
}

fn resolve_search_offset(input: &SearchInput) -> Option<i64> {
    input.offset.map(|value| value.max(0))
}

const PATH_QUERY_EXTENSIONS: &[&str] = &[
    ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".java", ".kt", ".swift", ".c", ".h",
    ".cpp", ".hpp", ".json", ".yaml", ".yml", ".toml", ".md",
];
const INDEX_FRESH_HOURS: i64 = 1;
const INDEX_RECENT_HOURS: i64 = 12;
const INDEX_STALE_HOURS: i64 = 48;

#[derive(Debug, Clone)]
struct PathQueryHint {
    normalized_path: String,
    basename: String,
}

#[derive(Debug, Clone)]
struct LocalPathProbe {
    absolute_path: String,
    display_path: String,
    parent_dir: String,
    modified_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone)]
struct LocalIndexEntry {
    project_id: Option<Uuid>,
    indexed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Git HEAD recorded at index time; drives out-of-session commit drift.
    indexed_commit: Option<String>,
}

#[derive(Debug, Clone)]
struct LocalProjectMapping {
    folder_path: String,
    project_id: Uuid,
    project_name: Option<String>,
    workspace_id: Option<Uuid>,
}

#[derive(Debug, Clone)]
struct LocalTwinRedirect {
    source_project_id: Uuid,
    target_project_id: Uuid,
    target_folder_path: String,
    indexed_root: String,
}

#[derive(Debug, Clone)]
struct ApiIndexHint {
    freshness: &'static str,
    confidence: &'static str,
    age_hours: Option<i64>,
    indexed_at: Option<chrono::DateTime<chrono::Utc>>,
    indicates_ready: bool,
    drift_detected: bool,
    recommendation: Option<String>,
}

#[derive(Debug, Clone)]
struct DirtyFileHint {
    absolute_path: String,
    display_path: String,
    modified_at: Option<chrono::DateTime<chrono::Utc>>,
    exists: bool,
}

#[derive(Debug, Clone, Default)]
struct DirtyFileSnapshot {
    /// Bounded copy for user-visible hints and hot-path shaping.
    hints: Vec<DirtyFileHint>,
    /// Complete known delta used by repair paths. This is never serialized.
    repair_hints: Vec<DirtyFileHint>,
    /// `Some` only when `git status` ran successfully for the checkout.
    git_worktree_dirty: Option<bool>,
}

#[derive(Debug, Clone)]
struct IndexHealth {
    freshness: &'static str,
    confidence: &'static str,
    age_hours: Option<i64>,
    scope_match: bool,
    drift_detected: bool,
    /// Number of locally-changed files (edited or deleted since the index
    /// snapshot) that drove `drift_detected`. Zero when drift came only from
    /// the query-derived probe or there is no local change signal.
    changed_file_count: usize,
    indexed_at: Option<String>,
    recommendation: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct LocalCheckoutTrust {
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree_dirty: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    drift: Option<bool>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct IndexTrustChecks {
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_project_match: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_project_match: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_match: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch_match: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_match: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_consistent: Option<bool>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct McpIndexTrustDiagnostics {
    #[serde(flatten)]
    server: SearchIndexTrustEnvelope,
    #[serde(skip_serializing_if = "Option::is_none")]
    local: Option<LocalCheckoutTrust>,
    checks: IndexTrustChecks,
}

#[derive(Debug, Clone, Default)]
struct ActiveIndexRepairStatus {
    attempted: bool,
    succeeded: bool,
    complete: bool,
    reason: Option<String>,
    age_secs_before: Option<i64>,
    changed_file_count: usize,
    files_indexed: Option<i64>,
    elapsed_ms: Option<u64>,
    timed_out: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct TargetedLocalDelta {
    files: Vec<Value>,
    deleted_paths: Vec<String>,
    rejected_paths: usize,
    processed_hints: usize,
    truncated: bool,
}

impl TargetedLocalDelta {
    fn complete(&self) -> bool {
        !self.truncated && self.rejected_paths == 0
    }
}

fn targeted_payload_content_bytes(payload: &Value) -> usize {
    payload
        .get("content")
        .and_then(Value::as_str)
        .map(str::len)
        .unwrap_or(0)
}

fn targeted_local_delta(
    folder_path: &str,
    hints: &[&DirtyFileHint],
    max_files: usize,
    max_content_bytes: usize,
) -> TargetedLocalDelta {
    let mut delta = TargetedLocalDelta::default();
    let mut seen = HashSet::new();
    let mut content_bytes = 0usize;
    for hint in hints {
        if delta.processed_hints >= max_files {
            delta.truncated = true;
            break;
        }
        let relative = ContextStreamClient::safe_project_relative_path(
            folder_path,
            &hint.absolute_path,
            hint.exists,
        );
        let Some(relative) = relative else {
            delta.rejected_paths += 1;
            delta.processed_hints += 1;
            continue;
        };
        if !seen.insert(relative.clone()) {
            delta.processed_hints += 1;
            continue;
        }
        if hint.exists {
            // Files above the ordinary 5 MiB indexing limit are policy
            // deletions and require no read. Files that are indexable but do
            // not fit this repair lane's byte budget are deferred untouched.
            let metadata_len = std::fs::metadata(&hint.absolute_path)
                .ok()
                .filter(|metadata| metadata.is_file())
                .map(|metadata| metadata.len() as usize);
            if metadata_len.is_some_and(|len| {
                len <= 5 * 1024 * 1024 && content_bytes.saturating_add(len) > max_content_bytes
            }) {
                delta.truncated = true;
                break;
            }
            match ContextStreamClient::targeted_text_file_decision(folder_path, &hint.absolute_path)
            {
                TargetedFileDecision::Upload(payload) => {
                    let bytes = targeted_payload_content_bytes(&payload);
                    if content_bytes.saturating_add(bytes) > max_content_bytes {
                        delta.truncated = true;
                        break;
                    }
                    content_bytes += bytes;
                    delta.files.push(payload);
                }
                TargetedFileDecision::Delete(path) => delta.deleted_paths.push(path),
                TargetedFileDecision::Reject => delta.rejected_paths += 1,
            }
        } else {
            delta.deleted_paths.push(relative);
        }
        delta.processed_hints += 1;
    }
    if delta.processed_hints < hints.len() {
        delta.truncated = true;
    }
    delta.deleted_paths.sort();
    delta.deleted_paths.dedup();
    delta
}

/// Returns the dirty-file hints that represent uncommitted drift versus the
/// indexed snapshot: files modified after `indexed_at` (or all tracked dirty
/// files when the index timestamp is unknown), plus files deleted on disk.
fn dirty_hints_indicating_drift(
    hints: &[DirtyFileHint],
    indexed_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Vec<&DirtyFileHint> {
    hints
        .iter()
        .filter(|hint| {
            // A deletion always drifts the index regardless of timestamps.
            if !hint.exists {
                return true;
            }
            match (hint.modified_at, indexed_at) {
                (Some(mtime), Some(indexed)) => mtime > indexed + chrono::Duration::seconds(2),
                // No known index time -> treat any tracked edit as drift.
                (Some(_), None) => true,
                (None, _) => false,
            }
        })
        .collect()
}

fn harmonize_project_index_state(response: &mut SearchResponse, health: Option<&IndexHealth>) {
    let Some(health) = health else {
        return;
    };
    if !health.scope_match || health.drift_detected {
        return;
    }

    let normalized = response
        .project_index_state
        .as_deref()
        .map(|state| state.trim().to_ascii_lowercase());
    // Only ever upgrades: an age is not a reason to label the index stale
    // (agents repeat "stale" to the person and reach for grep).
    let replacement = match (normalized.as_deref(), health.freshness) {
        (Some("partial" | "indexing" | "committing"), "fresh" | "recent") => Some("ready"),
        _ => None,
    };

    if let Some(state) = replacement {
        response.project_index_state = Some(state.to_string());
    }
}

impl IndexHealth {
    fn should_refresh(&self) -> bool {
        self.drift_detected || !self.scope_match || matches!(self.freshness, "stale" | "missing")
    }
}

fn should_surface_index_health_before_results(
    _health: &IndexHealth,
    _no_hits: bool,
    _scope_invalid: bool,
) -> bool {
    // Repair-first: never emit a pre-results index-health block (mirrors
    // `should_append_index_health_footer`). Honest signals — drift, scope
    // match/validity, and repair state — travel in the structured
    // `index_health` / `scope_reliability` payload instead of prose that agents
    // repeat to users or that steers them toward `git grep`.
    false
}

fn should_append_index_health_footer(
    health: &IndexHealth,
    _no_hits: bool,
    _scope_invalid: bool,
) -> bool {
    // Normal stale/drift handling is repair-first now. Keep index health in
    // structured telemetry for successful searches instead of emitting text
    // that agents repeat to users.
    let _ = health;
    false
}

/// Concise "files changed since indexing" line used by both the pre-results
/// block and the footer when drift is detected.
fn format_drift_change_note(health: &IndexHealth) -> Option<String> {
    if !health.drift_detected {
        return None;
    }
    if health.changed_file_count > 0 {
        Some(format!(
            "{} file(s) changed since last index; results may miss recent edits.",
            health.changed_file_count
        ))
    } else {
        Some("Local edits detected since last index; results may miss recent edits.".to_string())
    }
}

fn format_index_health_block(health: &IndexHealth, concise_text: bool) -> String {
    let mut text = String::new();
    let drift_note = format_drift_change_note(health);
    if concise_text {
        text.push_str(&format!(
            "Index health: freshness=`{}`.\n",
            health.freshness
        ));
        if let Some(note) = drift_note.as_deref() {
            text.push_str(&format!("{}\n", note));
        }
        if health.drift_detected || matches!(health.freshness, "stale" | "missing") {
            if let Some(recommendation) = health.recommendation.as_deref() {
                text.push_str(&format!("{}\n", recommendation));
            }
        }
    } else {
        let age_display = health
            .age_hours
            .map(|hours| format!("{}h old", hours))
            .unwrap_or_else(|| "age unknown".to_string());
        text.push_str(&format!(
            "Index health: freshness=`{}` ({}), confidence=`{}`.\n",
            health.freshness, age_display, health.confidence
        ));
        if let Some(note) = drift_note.as_deref() {
            text.push_str(&format!("{}\n", note));
        }
        if let Some(recommendation) = health.recommendation.as_deref() {
            text.push_str(&format!("{}\n", recommendation));
        }
    }
    text.push('\n');
    text
}

fn format_index_health_footer(health: &IndexHealth, concise_text: bool) -> String {
    let mut text = String::new();
    let drift_note = format_drift_change_note(health);
    if concise_text {
        text.push_str(&format!(
            "\n[Index advisory] freshness=`{}`. Results are usable, but they may miss recent edits.\n",
            health.freshness
        ));
        if let Some(note) = drift_note.as_deref() {
            text.push_str(&format!("{}\n", note));
        }
        if let Some(recommendation) = health.recommendation.as_deref() {
            text.push_str(&format!("{}\n", recommendation));
        }
    } else {
        let age_display = health
            .age_hours
            .map(|hours| format!("{}h old", hours))
            .unwrap_or_else(|| "age unknown".to_string());
        text.push_str(&format!(
            "\nIndex advisory: freshness=`{}` ({}), confidence=`{}`. Results are usable, but they may miss recent edits.\n",
            health.freshness, age_display, health.confidence
        ));
        if let Some(note) = drift_note.as_deref() {
            text.push_str(&format!("{}\n", note));
        }
        if let Some(recommendation) = health.recommendation.as_deref() {
            text.push_str(&format!("{}\n", recommendation));
        }
    }
    text
}

fn classify_index_freshness(age_hours: Option<i64>) -> &'static str {
    match age_hours {
        None => "unknown",
        Some(hours) if hours <= INDEX_FRESH_HOURS => "fresh",
        Some(hours) if hours <= INDEX_RECENT_HOURS => "recent",
        Some(hours) if hours <= INDEX_STALE_HOURS => "aging",
        Some(_) => "stale",
    }
}

fn index_freshness_severity(freshness: &str) -> i8 {
    match freshness {
        "fresh" => 0,
        "recent" => 1,
        "aging" => 2,
        "unknown" => 2,
        "stale" => 3,
        "missing" => 4,
        _ => 2,
    }
}

fn classify_confidence(score: i64) -> &'static str {
    if score >= 80 {
        "high"
    } else if score >= 55 {
        "medium"
    } else {
        "low"
    }
}

fn extract_api_index_hint(
    result: &SearchResponse,
    folder_path: Option<&str>,
    local_probe: Option<&LocalPathProbe>,
) -> Option<ApiIndexHint> {
    // Prefer the newest ingest time among the results. When the rows carry
    // none (e.g. a canonical index built on another machine), fall back to
    // the committed-index time in the trust envelope, so an index that is
    // days old is not reported as recent just because its rows are unstamped.
    let indexed_at = [
        result.ingested_at_max.as_deref(),
        result
            .index_trust
            .as_ref()
            .and_then(|trust| trust.indexed_at.as_deref()),
    ]
    .into_iter()
    .flatten()
    .find_map(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
    .map(|dt| dt.with_timezone(&chrono::Utc));
    // A project with a remote branch is kept at its head by the server: its
    // verdict replaces the age of the newest row (a quiet repository is not
    // stale), and while it syncs a moved head the index is still current
    // enough to use.
    let canonical = result
        .index_trust
        .as_ref()
        .and_then(|trust| trust.canonical.as_ref());
    let canonical_verified_at = canonical
        .filter(|canonical| canonical.is_current())
        .and_then(|canonical| canonical.verified_at.as_deref())
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
    let indexed_at = match (indexed_at, canonical_verified_at) {
        (Some(indexed), Some(verified)) => Some(indexed.max(verified)),
        (indexed, verified) => indexed.or(verified),
    };
    let age_hours = indexed_at.map(|ts| chrono::Utc::now().signed_duration_since(ts).num_hours());
    let state = result
        .project_index_state
        .as_deref()
        .map(|value| value.to_ascii_lowercase());
    let generation_seen = result
        .index_generation
        .or(result.result_generation_max)
        .unwrap_or(0)
        > 0;
    let indicates_ready = generation_seen
        || matches!(
            state.as_deref(),
            Some("ready" | "indexing" | "partial" | "stale" | "committing")
        )
        || indexed_at.is_some();
    if !indicates_ready {
        return None;
    }

    let freshness = if canonical.is_some_and(|canonical| canonical.is_current()) {
        "fresh"
    } else if canonical.is_some_and(|canonical| canonical.is_server_maintained()) {
        "recent"
    } else if let Some(age) = age_hours {
        classify_index_freshness(Some(age))
    } else {
        match state.as_deref() {
            Some("stale") => "stale",
            Some("partial") => "aging",
            // API reports healthy/active index state, but did not provide a timestamp.
            // Treat as recent rather than "missing" to avoid false-negative advisories.
            Some("ready" | "indexing" | "committing") => "recent",
            _ => "unknown",
        }
    };
    let confidence = if indexed_at.is_some() {
        "high"
    } else {
        "medium"
    };
    let recommendation = if freshness == "stale" {
        folder_path.map(|path| {
            format!(
                "Search reliability signals indicate stale index coverage. Results remain usable for existing indexed code; {}",
                hosted_index_refresh_instruction(path)
            )
        })
    } else {
        None
    };

    let drift_detected = match (local_probe, indexed_at) {
        (Some(probe), Some(indexed_time)) => probe
            .modified_at
            .map(|mtime| mtime > indexed_time + chrono::Duration::seconds(2))
            .unwrap_or(false),
        _ => false,
    };
    let recommendation = if drift_detected {
        let path = local_probe
            .map(|probe| probe.parent_dir.as_str())
            .or(folder_path)
            .unwrap_or("<folder>");
        Some(format!(
            "Detected local edits newer than indexed state. Results may miss those edits; {}",
            hosted_index_refresh_instruction(path)
        ))
    } else {
        recommendation
    };

    Some(ApiIndexHint {
        freshness,
        confidence,
        age_hours,
        indexed_at,
        indicates_ready,
        drift_detected,
        recommendation,
    })
}

fn extract_index_timestamp_value(result: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let body = result.get("data").unwrap_or(result);
    for key in [
        "ingested_at_max",
        "indexed_at",
        "last_indexed",
        "index_timestamp",
    ] {
        if let Some(raw) = body.get(key).and_then(|v| v.as_str()) {
            if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) {
                return Some(parsed.with_timezone(&chrono::Utc));
            }
        }
    }

    let state = body
        .get("project_index_state")
        .or_else(|| body.get("status"))
        .and_then(|v| v.as_str())
        .map(str::to_ascii_lowercase);
    if matches!(
        state.as_deref(),
        Some("indexing" | "partial" | "committing" | "processing" | "running" | "queued")
    ) {
        return None;
    }

    if let Some(raw) = body.get("last_updated").and_then(|v| v.as_str()) {
        if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) {
            return Some(parsed.with_timezone(&chrono::Utc));
        }
    }
    None
}

fn index_status_reports_indexed(result: &Value) -> bool {
    let body = result.get("data").unwrap_or(result);
    if let Some(indexed) = body.get("indexed").and_then(|v| v.as_bool()) {
        return indexed;
    }
    body.get("indexed_file_count")
        .or_else(|| body.get("indexed_files"))
        .or_else(|| body.get("file_count"))
        .and_then(|v| v.as_i64())
        .map(|count| count > 0)
        .unwrap_or(false)
}

fn normalize_index_freshness_value(raw: Option<&str>) -> Option<&'static str> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("fresh") => Some("fresh"),
        Some("recent") => Some("recent"),
        Some("aging") => Some("aging"),
        Some("stale") => Some("stale"),
        Some("missing") => Some("missing"),
        Some("unknown") => Some("unknown"),
        _ => None,
    }
}

fn extract_project_status_index_hint(
    result: &Value,
    folder_path: Option<&str>,
    local_probe: Option<&LocalPathProbe>,
) -> Option<ApiIndexHint> {
    let body = result.get("data").unwrap_or(result);
    let indexed_at = extract_index_timestamp_value(result);
    let age_hours = indexed_at.map(|ts| chrono::Utc::now().signed_duration_since(ts).num_hours());
    let explicit_freshness = normalize_index_freshness_value(
        body.get("index_freshness")
            .and_then(|v| v.as_str())
            .or_else(|| body.get("freshness").and_then(|v| v.as_str())),
    );
    let state = body
        .get("project_index_state")
        .or_else(|| body.get("status"))
        .and_then(|v| v.as_str())
        .map(str::to_ascii_lowercase);
    let indexed = index_status_reports_indexed(result);
    let indicates_ready = indexed
        || indexed_at.is_some()
        || matches!(
            state.as_deref(),
            Some("ready" | "indexing" | "partial" | "stale" | "committing")
        )
        || explicit_freshness.is_some();
    if !indicates_ready {
        return None;
    }

    // The server's verdict on the remote branch the index follows (API
    // migration 854) beats the age of the last write.
    let canonical_state = body
        .get("canonical_source")
        .and_then(|source| source.get("state"))
        .and_then(|state| state.as_str());
    let freshness = if canonical_state == Some("current") {
        "fresh"
    } else if canonical_state == Some("catching_up") {
        "recent"
    } else if let Some(age) = age_hours {
        classify_index_freshness(Some(age))
    } else if let Some(freshness) = explicit_freshness {
        freshness
    } else {
        match state.as_deref() {
            Some("stale") => "stale",
            Some("partial") => "aging",
            Some("ready" | "indexing" | "committing") => "recent",
            _ => "unknown",
        }
    };
    let confidence = if indexed_at.is_some() {
        "high"
    } else {
        "medium"
    };
    let recommendation = if freshness == "stale" {
        folder_path.map(|path| {
            format!(
                "Search reliability signals indicate stale index coverage. Results remain usable for existing indexed code; {}",
                hosted_index_refresh_instruction(path)
            )
        })
    } else {
        None
    };

    let drift_detected = match (local_probe, indexed_at) {
        (Some(probe), Some(indexed_time)) => probe
            .modified_at
            .map(|mtime| mtime > indexed_time + chrono::Duration::seconds(2))
            .unwrap_or(false),
        _ => false,
    };
    let recommendation = if drift_detected {
        let path = local_probe
            .map(|probe| probe.parent_dir.as_str())
            .or(folder_path)
            .unwrap_or("<folder>");
        Some(format!(
            "Detected local edits newer than indexed state. Results may miss those edits; {}",
            hosted_index_refresh_instruction(path)
        ))
    } else {
        recommendation
    };

    Some(ApiIndexHint {
        freshness,
        confidence,
        age_hours,
        indexed_at,
        indicates_ready,
        drift_detected,
        recommendation,
    })
}

fn merge_api_index_hints(
    search_hint: Option<ApiIndexHint>,
    status_hint: Option<ApiIndexHint>,
) -> Option<ApiIndexHint> {
    match (search_hint, status_hint) {
        (Some(search), Some(status))
            if index_freshness_severity(status.freshness)
                > index_freshness_severity(search.freshness) =>
        {
            Some(status)
        }
        (Some(search), Some(status)) if status.drift_detected && !search.drift_detected => {
            Some(status)
        }
        (Some(search), _) => Some(search),
        (None, Some(status)) => Some(status),
        (None, None) => None,
    }
}

/// The query without the quotes of a quoted literal; anything else as it is.
fn strip_wrapping_delimiters(value: &str) -> std::borrow::Cow<'_, str> {
    match quoted_literal(value) {
        Some(literal) => std::borrow::Cow::Owned(literal),
        None => std::borrow::Cow::Borrowed(value.trim()),
    }
}

fn has_wrapping_delimiters(value: &str) -> bool {
    quoted_literal(value).is_some()
}

fn strip_trailing_line_suffix(value: &str) -> String {
    let mut parts: Vec<&str> = value.split(':').collect();
    if parts.len() >= 3
        && parts
            .last()
            .map(|p| p.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false)
        && parts
            .get(parts.len() - 2)
            .map(|p| p.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false)
    {
        parts.truncate(parts.len() - 2);
        return parts.join(":");
    }

    if parts.len() >= 2
        && parts
            .last()
            .map(|p| p.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false)
    {
        parts.truncate(parts.len() - 1);
        return parts.join(":");
    }

    value.to_string()
}

fn normalize_path_like_query(query: &str) -> String {
    let mut normalized = strip_wrapping_delimiters(query).trim().replace('\\', "/");
    normalized = strip_trailing_line_suffix(&normalized);
    while normalized.starts_with("./") {
        normalized = normalized[2..].to_string();
    }
    normalized
}

fn looks_like_path_query(query: &str) -> bool {
    let trimmed = query.trim();
    let normalized = normalize_path_like_query(trimmed);
    if normalized.is_empty() || normalized.contains('\n') {
        return false;
    }

    // Require a path-dominant input. Mixed sentence/path fragments like
    // `foo(\"/a/b\" test` should not trigger path-aware retries.
    if normalized.split_whitespace().count() > 1 && !has_wrapping_delimiters(trimmed) {
        return false;
    }

    let normalized_lower = normalized.to_lowercase();
    normalized.contains('/')
        || normalized.starts_with("../")
        || PATH_QUERY_EXTENSIONS
            .iter()
            .any(|ext| normalized_lower.ends_with(ext))
}

fn path_query_hint(query: &str) -> Option<PathQueryHint> {
    if !looks_like_path_query(query) {
        return None;
    }

    let normalized_path = normalize_path_like_query(query);
    if normalized_path.is_empty() {
        return None;
    }

    let basename = normalized_path
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(normalized_path.as_str())
        .to_string();

    Some(PathQueryHint {
        normalized_path,
        basename,
    })
}

fn resolve_local_path_probe(query: &str, folder_path: Option<&str>) -> Option<LocalPathProbe> {
    let hint = path_query_hint(query)?;
    let mut candidates: Vec<PathBuf> = Vec::new();
    let hinted_path = PathBuf::from(&hint.normalized_path);
    if hinted_path.is_absolute() {
        candidates.push(hinted_path);
    }
    if let Some(root) = folder_path {
        candidates.push(Path::new(root).join(&hint.normalized_path));
    }
    candidates.push(PathBuf::from(&hint.normalized_path));

    let mut seen = HashSet::new();
    for candidate in candidates {
        let key = candidate.to_string_lossy().to_string();
        if !seen.insert(key) {
            continue;
        }
        if !candidate.is_file() {
            continue;
        }

        let display_path = if let Some(root) = folder_path {
            let root_path = Path::new(root);
            candidate
                .strip_prefix(root_path)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| candidate.to_string_lossy().to_string())
        } else {
            candidate.to_string_lossy().to_string()
        };

        let parent_dir = candidate
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| ".".to_string());

        let modified_at = std::fs::metadata(&candidate)
            .ok()
            .and_then(|m| m.modified().ok())
            .map(chrono::DateTime::<chrono::Utc>::from);

        return Some(LocalPathProbe {
            absolute_path: candidate.to_string_lossy().to_string(),
            display_path,
            parent_dir,
            modified_at,
        });
    }

    None
}

fn index_scope_path_is_file(index_scope_path: &str) -> bool {
    std::fs::metadata(index_scope_path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

fn read_local_index_entry(folder_path: &str) -> Option<LocalIndexEntry> {
    let index_file = dirs::home_dir()?
        .join(".contextstream")
        .join("indexed-projects.json");
    let content = std::fs::read_to_string(index_file).ok()?;
    let data: Value = serde_json::from_str(&content).ok()?;
    let projects = data.get("projects")?.as_object()?;

    let folder = Path::new(folder_path);
    let mut best: Option<(usize, LocalIndexEntry)> = None;
    for (project_path, info) in projects {
        if !folder.starts_with(Path::new(project_path)) {
            continue;
        }
        if index_scope_path_is_file(project_path) {
            continue;
        }

        let project_id = info
            .get("project_id")
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok());
        let indexed_at = info
            .get("indexed_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));
        let indexed_commit = info
            .get("indexed_commit")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let match_len = project_path.len();

        if best
            .as_ref()
            .map(|(best_len, _)| match_len > *best_len)
            .unwrap_or(true)
        {
            best = Some((
                match_len,
                LocalIndexEntry {
                    project_id,
                    indexed_at,
                    indexed_commit,
                },
            ));
        }
    }

    best.map(|(_, entry)| entry)
}

fn local_git_remote_url(folder_path: &str) -> Option<String> {
    // Remote identity authorizes automatic twin routing, so stale values are
    // not accepted. A miss schedules the bounded probe and fails closed now.
    let output = cached_git_output(
        folder_path,
        "remote",
        &["config", "--get", "remote.origin.url"],
        false,
    )?;
    let value = String::from_utf8_lossy(&output).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn repo_identity_component(value: &str) -> Option<String> {
    let component: String = value
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        .collect();
    (!component.is_empty() && !matches!(component.as_str(), "." | "..")).then_some(component)
}

fn repo_host_identity_component(value: &str) -> Option<String> {
    let component = value.trim().to_ascii_lowercase();
    if component.is_empty()
        || matches!(component.as_str(), "." | "..")
        || component.starts_with('.')
        || component.ends_with('.')
        || component.contains("..")
        || component.chars().any(|character| {
            !(character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | ':'))
        })
    {
        return None;
    }
    Some(component)
}

fn repo_identity_key(value: &str) -> Option<String> {
    let raw = value.trim().trim_end_matches('/');
    if raw.is_empty() {
        return None;
    }

    let (host, raw_path) = if raw.contains("://") {
        let url = reqwest::Url::parse(raw).ok()?;
        let host = url.host_str()?.to_ascii_lowercase();
        let default_port = match url.scheme() {
            "http" => Some(80),
            "https" => Some(443),
            "ssh" => Some(22),
            "git" => Some(9418),
            _ => None,
        };
        let host = match url.port() {
            Some(port) if Some(port) != default_port => {
                format!("{}:{}", host, port)
            }
            _ => host,
        };
        (host, url.path().to_string())
    } else if let Some((authority, path)) = raw.split_once(':') {
        // SCP-like Git syntax: git@host:group/subgroup/repo.git.
        if authority.contains('/') || path.is_empty() {
            return None;
        }
        let host = authority
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority)
            .trim()
            .to_ascii_lowercase();
        (host, path.to_string())
    } else {
        // Scheme-less host/path form. Local filesystem remotes are not stable
        // cross-machine identities and therefore do not authorize twin reads.
        let (authority, path) = raw.split_once('/')?;
        if !authority.contains('.') && !authority.eq_ignore_ascii_case("localhost") {
            return None;
        }
        let host = authority
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority)
            .trim()
            .to_ascii_lowercase();
        (host, path.to_string())
    };
    let host = repo_host_identity_component(host.trim_matches(['[', ']']))?;
    let mut parts = raw_path
        .trim_matches('/')
        .split('/')
        .filter(|part| !part.trim().is_empty())
        .map(repo_identity_component)
        .collect::<Option<Vec<_>>>()?;
    let last = parts.last_mut()?;
    if last.ends_with(".git") {
        last.truncate(last.len().saturating_sub(4));
    }
    if last.is_empty() {
        return None;
    }
    Some(format!("{}/{}", host, parts.join("/")))
}

fn enumerate_local_project_mappings() -> Vec<LocalProjectMapping> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut by_checkout: HashMap<(Uuid, String), LocalProjectMapping> = HashMap::new();
    let mut consider = |folder: &str,
                        project_id: Option<Uuid>,
                        project_name: Option<String>,
                        workspace_id: Option<Uuid>| {
        let Some(project_id) = project_id else {
            return;
        };
        let p = Path::new(folder);
        if !p.is_dir() || p.parent().is_none() {
            return;
        }
        let normalized_folder = std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_string();
        let entry = by_checkout
            .entry((project_id, normalized_folder.clone()))
            .or_insert_with(|| LocalProjectMapping {
                folder_path: normalized_folder,
                project_id,
                project_name: project_name.clone(),
                workspace_id,
            });
        if entry.project_name.is_none() {
            entry.project_name = project_name;
        }
        if entry.workspace_id.is_none() {
            entry.workspace_id = workspace_id;
        }
    };

    if let Ok(content) = std::fs::read_to_string(home.join(".contextstream").join("mappings.json"))
    {
        if let Ok(data) = serde_json::from_str::<Value>(&content) {
            let mappings = data
                .get("mappings")
                .and_then(|v| v.as_array())
                .cloned()
                .or_else(|| data.as_array().cloned())
                .unwrap_or_default();
            for mapping in mappings {
                let Some(path) = mapping.get("path").and_then(|v| v.as_str()) else {
                    continue;
                };
                let project_id = mapping
                    .get("project_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s).ok());
                let project_name = mapping
                    .get("project_name")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let workspace_id = mapping
                    .get("workspace_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s).ok());
                consider(path, project_id, project_name, workspace_id);
            }
        }
    }

    if let Ok(content) =
        std::fs::read_to_string(home.join(".contextstream").join("indexed-projects.json"))
    {
        if let Ok(data) = serde_json::from_str::<Value>(&content) {
            if let Some(projects) = data.get("projects").and_then(|v| v.as_object()) {
                for (path, info) in projects {
                    let project_id = info
                        .get("project_id")
                        .and_then(|v| v.as_str())
                        .and_then(|s| Uuid::parse_str(s).ok());
                    consider(path, project_id, None, None);
                }
            }
        }
    }

    by_checkout.into_values().collect()
}

/// Repo identity is authoritative for twin binding: two checkouts of the SAME
/// remote (on different machines) should bind, but two DIFFERENT repos that
/// merely share a name or path leaf must NOT — binding them is the cross-repo
/// provenance leak (e.g. an `mcp` folder pulling in `contextstream` chunks).
fn find_local_twin(project: &Project, workspace_id: Option<Uuid>) -> Option<LocalProjectMapping> {
    let requested_repo = project
        .repository_url
        .as_deref()
        .and_then(repo_identity_key)?;

    let mut matches = Vec::new();
    for mapping in enumerate_local_project_mappings() {
        let Some(bound_workspace_id) = mcp_session::auto_init::checkout_binding_workspace(
            &mapping.folder_path,
            mapping.project_id,
        ) else {
            continue;
        };
        if mapping.workspace_id != Some(bound_workspace_id)
            || workspace_id.is_some_and(|expected| expected != bound_workspace_id)
        {
            continue;
        }
        if project
            .path
            .as_deref()
            .is_some_and(|path| indexed_root_matches_local_folder(path, &mapping.folder_path))
        {
            continue;
        }

        let local_repo = local_git_remote_url(&mapping.folder_path)
            .as_deref()
            .and_then(repo_identity_key);
        if local_repo.as_deref() != Some(requested_repo.as_str()) {
            // Automatic cross-machine twin routing requires positive remote
            // repository identity on both sides. Names and path leaves are UX
            // hints only and can never authorize a local content read/write.
            continue;
        }
        matches.push(mapping);
    }

    (matches.len() == 1).then(|| matches.remove(0))
}

fn read_local_project_root_for_project(project_id: Option<Uuid>) -> Option<String> {
    let project_id = project_id?;
    if let Some(root) = read_current_config_root_for_project(Some(project_id)) {
        return Some(root);
    }
    let index_file = dirs::home_dir()?
        .join(".contextstream")
        .join("indexed-projects.json");
    let content = std::fs::read_to_string(index_file).ok()?;
    let data: Value = serde_json::from_str(&content).ok()?;
    let projects = data.get("projects")?.as_object()?;
    let mut candidates = Vec::new();
    for (project_path, info) in projects {
        if index_scope_path_is_file(project_path) {
            continue;
        }
        let Some(candidate_id) = info
            .get("project_id")
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            continue;
        };
        if candidate_id != project_id {
            continue;
        }

        let candidate = Path::new(project_path);
        if candidate.is_dir()
            && mcp_session::auto_init::checkout_binding_workspace(project_path, project_id)
                .is_some()
        {
            let normalized = std::fs::canonicalize(candidate)
                .unwrap_or_else(|_| candidate.to_path_buf())
                .to_string_lossy()
                .to_string();
            if !candidates.contains(&normalized) {
                candidates.push(normalized);
            }
        }
    }

    (candidates.len() == 1).then(|| candidates.remove(0))
}

fn read_current_config_root_for_project(project_id: Option<Uuid>) -> Option<String> {
    let project_id = project_id?;
    let mut current = std::env::current_dir().ok()?;

    loop {
        let config_path = current.join(".contextstream").join("config.json");
        if config_path.exists() {
            let content = std::fs::read_to_string(&config_path).ok()?;
            let config: Value = serde_json::from_str(&content).ok()?;
            let candidate_id = config
                .get("project_id")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            if candidate_id == Some(project_id) {
                let root = current.to_string_lossy().to_string();
                if mcp_session::auto_init::checkout_binding_workspace(&root, project_id).is_some() {
                    return Some(root);
                }
                return None;
            }
        }

        if !current.pop() {
            break;
        }
        if current.as_os_str().is_empty() || current == Path::new("/") {
            break;
        }
        if let Some(home) = dirs::home_dir() {
            if current == home {
                break;
            }
        }
    }

    None
}

fn read_dirty_file_snapshot(folder_path: Option<&str>) -> DirtyFileSnapshot {
    let Some(folder_path) = folder_path else {
        return DirtyFileSnapshot::default();
    };
    let (git_dirty, git_worktree_dirty) = read_git_dirty_file_snapshot(folder_path);
    let repair_hints =
        merge_dirty_file_hints(read_recorded_dirty_file_hints(folder_path), git_dirty);
    let mut hints = repair_hints.clone();
    sort_and_limit_dirty_file_hints(&mut hints);
    DirtyFileSnapshot {
        hints,
        repair_hints,
        git_worktree_dirty,
    }
}

#[cfg(test)]
fn read_git_dirty_file_hints(folder_path: &str) -> Vec<DirtyFileHint> {
    read_git_dirty_file_snapshot(folder_path).0
}

fn read_recorded_dirty_file_hints(folder_path: &str) -> Vec<DirtyFileHint> {
    let Some(state_path) =
        dirs::home_dir().map(|h| h.join(".contextstream").join("dirty-files.json"))
    else {
        return Vec::new();
    };
    let Ok(content) = std::fs::read_to_string(state_path) else {
        return Vec::new();
    };
    let Ok(data) = serde_json::from_str::<Value>(&content) else {
        return Vec::new();
    };

    let Some(workspaces) = data.get("workspaces").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let folder = Path::new(folder_path);
    let mut selected_files: Option<&serde_json::Map<String, Value>> = None;
    let mut best_score = 0usize;

    for (tracked_root, entry) in workspaces {
        let tracked = Path::new(tracked_root);
        let score = if folder.starts_with(tracked) {
            10_000usize + tracked.components().count()
        } else if tracked.starts_with(folder) {
            tracked.components().count()
        } else {
            continue;
        };
        if score <= best_score {
            continue;
        }
        let Some(files) = entry.get("files").and_then(|v| v.as_object()) else {
            continue;
        };
        selected_files = Some(files);
        best_score = score;
    }

    let Some(files) = selected_files else {
        return Vec::new();
    };

    let cutoff = chrono::Utc::now() - chrono::Duration::hours(DIRTY_FILE_RETENTION_HOURS);
    let mut hints: Vec<DirtyFileHint> = files
        .iter()
        .filter_map(|(abs_path, ts_value)| {
            let modified_at = ts_value
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc));
            if modified_at.map(|ts| ts < cutoff).unwrap_or(false) {
                return None;
            }

            // A file recorded for a parent folder that is not inside this
            // checkout is not one of its changes, and its absolute path is
            // never shown.
            let display_path = Path::new(abs_path)
                .strip_prefix(folder)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))?;

            Some(DirtyFileHint {
                absolute_path: abs_path.clone(),
                display_path,
                modified_at,
                exists: Path::new(abs_path).exists(),
            })
        })
        .collect();

    sort_dirty_file_hints(&mut hints);
    hints
}

fn read_git_dirty_file_snapshot(folder_path: &str) -> (Vec<DirtyFileHint>, Option<bool>) {
    let folder = Path::new(folder_path);
    if !folder.is_dir() {
        return (Vec::new(), None);
    }

    let Some(stdout) = cached_git_output(
        folder_path,
        "status",
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        true,
    ) else {
        return (Vec::new(), None);
    };

    let hints = parse_git_status_dirty_hints(folder, &stdout);
    let dirty = !stdout.is_empty();
    (hints, Some(dirty))
}

fn parse_git_status_dirty_hints(folder: &Path, stdout: &[u8]) -> Vec<DirtyFileHint> {
    let mut hints = Vec::new();
    let mut entries = stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty());

    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }

        let x = entry[0] as char;
        let y = entry[1] as char;
        if x == '!' && y == '!' {
            continue;
        }

        let path = String::from_utf8_lossy(&entry[3..])
            .trim()
            .replace('\\', "/");
        if path.is_empty() {
            continue;
        }

        let is_rename = matches!(x, 'R') || matches!(y, 'R');
        let is_rename_or_copy = is_rename || matches!(x, 'C') || matches!(y, 'C');
        let mut rename_source = None;
        if is_rename_or_copy {
            // In porcelain v1 -z, rename/copy records include the old path as
            // the next NUL-delimited field. We track the destination path and
            // consume the source path so it is not parsed as a separate entry.
            rename_source = entries.next().and_then(|source| {
                let source = String::from_utf8_lossy(source).trim().replace('\\', "/");
                (!source.is_empty()).then_some(source)
            });
        }

        let absolute_path = folder.join(Path::new(&path));
        let exists = absolute_path.exists();
        let modified_at = absolute_path
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .map(chrono::DateTime::<chrono::Utc>::from);

        hints.push(DirtyFileHint {
            absolute_path: absolute_path.to_string_lossy().to_string(),
            display_path: path,
            modified_at,
            exists,
        });
        if is_rename {
            if let Some(source) = rename_source {
                hints.push(DirtyFileHint {
                    absolute_path: folder.join(&source).to_string_lossy().to_string(),
                    display_path: source,
                    modified_at: None,
                    // A rename must remove the old indexed path even when a
                    // racy filesystem probe still sees something there.
                    exists: false,
                });
            }
        }
    }

    sort_dirty_file_hints(&mut hints);
    hints
}

fn merge_dirty_file_hints(
    recorded: Vec<DirtyFileHint>,
    git_dirty: Vec<DirtyFileHint>,
) -> Vec<DirtyFileHint> {
    let mut by_path: HashMap<String, DirtyFileHint> = HashMap::new();
    for hint in recorded.into_iter().chain(git_dirty) {
        let key = hint.absolute_path.replace('\\', "/");
        by_path
            .entry(key)
            .and_modify(|existing| {
                existing.exists = existing.exists || hint.exists;
                if hint.modified_at > existing.modified_at {
                    existing.modified_at = hint.modified_at;
                }
                if hint.display_path.len() < existing.display_path.len() {
                    existing.display_path = hint.display_path.clone();
                }
            })
            .or_insert(hint);
    }

    let mut hints: Vec<DirtyFileHint> = by_path.into_values().collect();
    sort_dirty_file_hints(&mut hints);
    hints
}

fn sort_dirty_file_hints(hints: &mut [DirtyFileHint]) {
    hints.sort_by(|a, b| {
        b.modified_at
            .cmp(&a.modified_at)
            .then_with(|| a.display_path.cmp(&b.display_path))
    });
}

fn sort_and_limit_dirty_file_hints(hints: &mut Vec<DirtyFileHint>) {
    sort_dirty_file_hints(hints);
    hints.truncate(DIRTY_FILE_DISPLAY_LIMIT.max(DRIFT_SYNC_MAX_FILES + 1));
}

/// Current git HEAD commit SHA for a folder, or None when it isn't a git repo
/// (or git is unavailable). Mirrors `local_git_remote_url`.
fn git_head_sha(folder_path: &str) -> Option<String> {
    let output = cached_git_output(folder_path, "head", &["rev-parse", "HEAD"], true)?;
    let value = String::from_utf8_lossy(&output).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn git_branch_name(folder_path: &str) -> Option<String> {
    let output = cached_git_output(
        folder_path,
        "branch",
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        true,
    )?;
    let value = String::from_utf8_lossy(&output).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn response_generation_consistency(
    response: &SearchResponse,
    trust: &SearchIndexTrustEnvelope,
) -> Option<bool> {
    // A consistency verdict is meaningful only when every returned result had
    // generation metadata. Missing coverage (legacy/zero-result) and partial
    // coverage both remain explicitly unknown.
    if trust.result_generation_coverage_complete != Some(true) {
        return None;
    }

    let mut signals = Vec::with_capacity(3);
    if let Some(index_generation) = response.index_generation {
        signals.push(index_generation == trust.committed_generation);
    }
    if let Some(server_consistent) = trust.result_generation_consistent {
        signals.push(server_consistent);
    }
    if let Some(max_generation) = response.result_generation_max {
        let min_is_valid = response
            .result_generation_min
            .map(|min_generation| min_generation >= 0 && min_generation <= max_generation)
            .unwrap_or(true);
        signals.push(min_is_valid && max_generation <= trust.committed_generation);
    }

    (!signals.is_empty()).then(|| signals.into_iter().all(|consistent| consistent))
}

fn build_mcp_index_trust_diagnostics(
    response: &SearchResponse,
    resolved_project_id: Option<Uuid>,
    local_project_id: Option<Uuid>,
    local_repository: Option<String>,
    local_branch: Option<String>,
    local_commit_sha: Option<String>,
    local_indexed_at_known: bool,
    git_worktree_dirty: Option<bool>,
    index_health: Option<&IndexHealth>,
) -> Option<McpIndexTrustDiagnostics> {
    let server = response.index_trust.clone()?;
    let resolved_project_match =
        resolved_project_id.map(|project_id| project_id == server.project_id);
    let local_project_match = local_project_id.map(|project_id| project_id == server.project_id);
    let repository_match = match (server.repository.as_deref(), local_repository.as_deref()) {
        (Some(server), Some(local)) => Some(server == local),
        _ => None,
    };
    let branch_match = match (server.source_branch.as_deref(), local_branch.as_deref()) {
        (Some(server), Some(local)) => Some(server == local),
        _ => None,
    };
    let commit_match = match (
        server.source_commit_sha.as_deref(),
        local_commit_sha.as_deref(),
    ) {
        (Some(server), Some(local)) => Some(server == local),
        _ => None,
    };
    let checkout_comparable = !matches!(resolved_project_match, Some(false))
        && !matches!(local_project_match, Some(false))
        && !matches!(repository_match, Some(false))
        && !matches!(branch_match, Some(false))
        && !matches!(commit_match, Some(false));
    let local_drift = if index_health.is_some_and(|health| health.drift_detected) {
        Some(true)
    } else if checkout_comparable
        && git_worktree_dirty.is_some()
        && (local_indexed_at_known || server.indexed_at.is_some())
    {
        Some(false)
    } else {
        None
    };

    let local = LocalCheckoutTrust {
        project_id: local_project_id,
        repository: local_repository,
        branch: local_branch,
        commit_sha: local_commit_sha,
        worktree_dirty: git_worktree_dirty,
        drift: local_drift,
    };
    let has_local_metadata = local.project_id.is_some()
        || local.repository.is_some()
        || local.branch.is_some()
        || local.commit_sha.is_some()
        || local.worktree_dirty.is_some()
        || local.drift.is_some();

    Some(McpIndexTrustDiagnostics {
        checks: IndexTrustChecks {
            resolved_project_match,
            local_project_match,
            repository_match,
            branch_match,
            commit_match,
            generation_consistent: response_generation_consistency(response, &server),
        },
        server,
        local: has_local_metadata.then_some(local),
    })
}

fn format_index_trust_mismatch(diagnostics: &McpIndexTrustDiagnostics) -> Option<String> {
    let mut mismatches = Vec::new();
    if diagnostics.checks.resolved_project_match == Some(false)
        || diagnostics.checks.local_project_match == Some(false)
    {
        mismatches.push("project");
    }
    if diagnostics.checks.repository_match == Some(false) {
        mismatches.push("repository");
    }
    // A project whose index follows its remote branch differs from a checkout
    // on another branch or commit by design: the checkout's own changes reach
    // search through its sync bridge, and the rest is the remote's head.
    let follows_remote = diagnostics
        .server
        .canonical
        .as_ref()
        .is_some_and(|canonical| canonical.is_server_maintained());
    if diagnostics.checks.branch_match == Some(false) && !follows_remote {
        mismatches.push("branch");
    }
    if diagnostics.checks.commit_match == Some(false) && !follows_remote {
        mismatches.push("commit");
    }
    if diagnostics.checks.generation_consistent == Some(false) {
        mismatches.push("generation");
    }
    if mismatches.is_empty() {
        None
    } else {
        Some(format!(
            "[INDEX_TRUST] Search provenance does not match the active checkout ({}) — refresh this checkout's index before relying on missing or ghost paths.",
            mismatches.join(", ")
        ))
    }
}

/// Drift from a change committed OUTSIDE this session: true only when an indexed
/// commit was recorded and the current HEAD differs. Unknown HEAD (non-git
/// folder or git failure) is treated as no drift, so those folders fall back to
/// the mtime / dirty-file signals.
fn commit_indicates_drift(indexed_commit: Option<&str>, current_head: Option<&str>) -> bool {
    matches!((indexed_commit, current_head), (Some(i), Some(h)) if i != h)
}

fn build_index_health(
    folder_path: Option<&str>,
    resolved_project_id: Option<Uuid>,
    local_probe: Option<&LocalPathProbe>,
    local_entry: Option<LocalIndexEntry>,
    api_hint: Option<ApiIndexHint>,
    dirty_hints: &[DirtyFileHint],
) -> Option<IndexHealth> {
    let folder_path = folder_path?;

    let Some(local_entry) = local_entry else {
        if let Some(api) = api_hint {
            // No local metadata: reconcile the API-reported drift with the
            // local working-tree change signal (the API can't see uncommitted
            // edits, so dirty files are authoritative for drift here).
            let dirty_drift = dirty_hints_indicating_drift(dirty_hints, api.indexed_at);
            let drift_detected = api.drift_detected || !dirty_drift.is_empty();
            let recommendation = if !dirty_drift.is_empty() && api.recommendation.is_none() {
                Some(format!(
                    "Detected local edits newer than indexed state. {}",
                    hosted_index_refresh_instruction(folder_path)
                ))
            } else {
                api.recommendation
            };
            return Some(IndexHealth {
                freshness: api.freshness,
                confidence: api.confidence,
                age_hours: api.age_hours,
                scope_match: true,
                drift_detected,
                changed_file_count: dirty_drift.len(),
                indexed_at: api.indexed_at.map(|ts| ts.to_rfc3339()),
                recommendation,
            });
        }
        // No local metadata and no API hint: index is effectively missing.
        // Any tracked dirty file is drift relative to a non-existent index.
        let dirty_drift = dirty_hints_indicating_drift(dirty_hints, None);
        let recommendation = Some(format!(
            "No exact-checkout index metadata is available. {}",
            hosted_index_refresh_instruction(folder_path)
        ));
        return Some(IndexHealth {
            freshness: "missing",
            confidence: "low",
            age_hours: None,
            scope_match: false,
            drift_detected: !dirty_drift.is_empty(),
            changed_file_count: dirty_drift.len(),
            indexed_at: None,
            recommendation,
        });
    };

    let mut age_hours = local_entry
        .indexed_at
        .map(|ts| chrono::Utc::now().signed_duration_since(ts).num_hours());
    let mut freshness = classify_index_freshness(age_hours);
    let mut indexed_at = local_entry.indexed_at;
    let mut api_recommendation = None;
    if let Some(api) = api_hint.as_ref() {
        if index_freshness_severity(api.freshness) > index_freshness_severity(freshness) {
            freshness = api.freshness;
            age_hours = api.age_hours.or(age_hours);
            indexed_at = api.indexed_at.or(indexed_at);
            api_recommendation = api.recommendation.clone();
        }
    }
    let scope_match = match (resolved_project_id, local_entry.project_id) {
        (Some(resolved), Some(local)) => resolved == local,
        (None, _) => true,
        _ => false,
    };
    // Drift is detected from two independent signals: the query-derived probe
    // (the file the query named), and the local dirty-file tracker (any edited
    // or deleted file recorded by the PostToolUse hook). The latter is what
    // catches drift for ordinary keyword/semantic queries.
    let probe_drift = match (local_probe, local_entry.indexed_at) {
        (Some(probe), Some(indexed_at)) => probe
            .modified_at
            .map(|mtime| mtime > indexed_at + chrono::Duration::seconds(2))
            .unwrap_or(false),
        _ => false,
    };
    let dirty_drift = dirty_hints_indicating_drift(dirty_hints, local_entry.indexed_at);
    let changed_file_count = dirty_drift.len();
    let api_drift = api_hint
        .as_ref()
        .map(|hint| hint.drift_detected)
        .unwrap_or(false);
    // Drift from a commit made outside this session: the indexed commit was
    // recorded and HEAD has since moved. Only probes git when a commit is on
    // record, so non-git folders and pre-existing entries are unaffected.
    let current_head = if local_entry.indexed_commit.is_some() {
        git_head_sha(folder_path)
    } else {
        None
    };
    let commit_drift = commit_indicates_drift(
        local_entry.indexed_commit.as_deref(),
        current_head.as_deref(),
    );
    let drift_detected = probe_drift || !dirty_drift.is_empty() || api_drift || commit_drift;

    let mut score = 50i64;
    score += if scope_match { 20 } else { -25 };
    score += match freshness {
        "fresh" => 20,
        "recent" => 12,
        "aging" => -8,
        "stale" => -22,
        _ => -10,
    };
    if drift_detected {
        score -= 25;
    }
    let confidence = classify_confidence(score.clamp(0, 100));

    let recommendation_path = local_probe
        .map(|p| p.parent_dir.as_str())
        .unwrap_or(folder_path);
    let recommendation = if drift_detected {
        Some(format!(
            "Detected local edits newer than indexed state. {}",
            hosted_index_refresh_instruction(recommendation_path)
        ))
    } else if !scope_match {
        Some(format!(
            "Index metadata points at a different project scope. {}",
            hosted_index_refresh_instruction(recommendation_path)
        ))
    } else if freshness == "stale" {
        api_recommendation.or_else(|| {
            Some(format!(
                "Index metadata is older than {} hours. {}",
                INDEX_STALE_HOURS,
                hosted_index_refresh_instruction(recommendation_path)
            ))
        })
    } else {
        None
    };

    Some(IndexHealth {
        freshness,
        confidence,
        age_hours,
        scope_match,
        drift_detected,
        changed_file_count,
        indexed_at: indexed_at.map(|ts| ts.to_rfc3339()),
        recommendation,
    })
}

async fn maybe_repair_active_index_before_search(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    explicit_project_id: Option<Uuid>,
    resolved_folder_project_id: Option<Uuid>,
    local_index_project_id: Option<Uuid>,
    session_project_id: Option<Uuid>,
    folder_path: Option<&str>,
    dirty_hints: &[DirtyFileHint],
) -> ActiveIndexRepairStatus {
    let mut status = ActiveIndexRepairStatus::default();
    let Some(project_id) = drift_ingest_project_id(
        explicit_project_id,
        resolved_folder_project_id,
        local_index_project_id,
        session_project_id,
    ) else {
        return status;
    };
    let Some(folder_path) = folder_path else {
        return status;
    };
    let folder = Path::new(folder_path);
    if !folder.is_dir() || folder.parent().is_none() {
        return status;
    }

    let indexed_at = ContextStreamClient::local_indexed_at(folder_path);
    let age_secs = ContextStreamClient::local_index_age_secs(folder_path);
    let dirty_drift = dirty_hints_indicating_drift(dirty_hints, indexed_at);
    let hot_threshold_secs = super::index_keeper::active_hot_threshold_secs();
    let inprogress_age_secs =
        ContextStreamClient::local_indexing_started_at(folder_path).map(|started| {
            chrono::Utc::now()
                .signed_duration_since(started)
                .num_seconds()
        });

    let reason = if !dirty_drift.is_empty() {
        "drift"
    } else if let Some(age) = age_secs {
        if age < hot_threshold_secs {
            return status;
        }
        if age >= INDEX_STALE_HOURS * 60 * 60 {
            "stale"
        } else {
            "not_hot"
        }
    } else {
        match inprogress_age_secs {
            Some(secs) if secs < ACTIVE_INDEX_IN_PROGRESS_GRACE_SECS => return status,
            Some(_) => "stranded",
            None => "missing",
        }
    };

    if active_index_ingest_held(project_id, folder_path) {
        return status;
    }
    let Some(bound_workspace_id) = validated_checkout_content_workspace(
        client,
        folder_path,
        workspace_id,
        project_id,
        "search_preflight",
    )
    .await
    else {
        return status;
    };

    let targeted_all_known = dirty_drift.len() <= DRIFT_BACKGROUND_TOTAL_MAX_FILES;
    let targeted_hints = (reason == "drift").then(|| {
        dirty_drift
            .iter()
            .take(DRIFT_BACKGROUND_TOTAL_MAX_FILES)
            .map(|hint| (*hint).clone())
            .collect::<Vec<_>>()
    });
    let targeted_delta = targeted_hints.as_ref().map(|hints| {
        let refs = hints.iter().collect::<Vec<_>>();
        targeted_local_delta(
            folder_path,
            &refs,
            DRIFT_SYNC_MAX_FILES,
            DRIFT_SYNC_MAX_BYTES,
        )
    });
    if targeted_delta.as_ref().is_some_and(|delta| {
        delta.files.is_empty() && delta.deleted_paths.is_empty() && delta.rejected_paths > 0
    }) {
        tracing::warn!(
            path_chars = folder_path.chars().count(),
            project_id = %project_id,
            "search preflight skipped because every changed path failed canonical containment"
        );
        return status;
    }

    status.attempted = true;
    status.reason = Some(reason.to_string());
    status.age_secs_before = age_secs;
    status.changed_file_count = dirty_drift.len();

    // The preflight's budget covers everything below that may wait for
    // another process (the machine's index registry, the checkout's state) or
    // for git: each such wait ends by its deadline, and what is not done by
    // then is left to a background run.
    let deadline = Instant::now() + ACTIVE_INDEX_PREFLIGHT_TIMEOUT;
    mcp_client::wait_deadline::within(Some(deadline), || {
        ContextStreamClient::write_indexing_started(folder_path, project_id)
    });

    // A full checkout walk is never allowed to sit in front of retrieval: an
    // async timeout cannot preempt synchronous filesystem traversal. Missing,
    // stale, and stranded indexes therefore repair strictly in a blocking-pool
    // background task. Only the bounded exact-file delta below may delay the
    // current search.
    if targeted_delta.is_none() {
        spawn_active_index_background_retry(
            client.clone(),
            bound_workspace_id,
            project_id,
            folder_path.to_string(),
            "search_preflight_background",
            None,
            false,
        );
        status.elapsed_ms = Some(0);
        return status;
    }

    let delta = targeted_delta.as_ref().expect("checked above");
    if delta.files.is_empty() && delta.deleted_paths.is_empty() {
        if delta.truncated {
            spawn_active_index_background_retry(
                client.clone(),
                bound_workspace_id,
                project_id,
                folder_path.to_string(),
                "search_preflight_deferred",
                targeted_hints,
                targeted_all_known,
            );
        }
        return status;
    }
    if mcp_session::auto_init::checkout_binding_workspace(folder_path, project_id)
        != Some(bound_workspace_id)
    {
        tracing::warn!(
            path_chars = folder_path.chars().count(),
            project_id = %project_id,
            "search preflight exact repair skipped because checkout identity changed while reading payloads"
        );
        return status;
    }

    let started = std::time::Instant::now();
    let ingest_result = tokio::time::timeout_at(
        deadline.into(),
        mcp_client::wait_deadline::scope(
            deadline,
            client.ingest_files_from_hook(
                project_id,
                bound_workspace_id,
                delta.files.clone(),
                delta.deleted_paths.clone(),
                false,
                Some("search_preflight"),
                Some(folder_path),
                false,
                true,
            ),
        ),
    )
    .await;
    match ingest_result {
        Ok(Ok(result)) => {
            status.succeeded = true;
            let committed = result.committed;
            status.complete = delta.complete()
                && targeted_all_known
                && committed
                && result.deferred_paths.is_empty();
            if status.complete {
                mcp_client::wait_deadline::within(Some(deadline), || {
                    ContextStreamClient::write_index_status(folder_path, project_id)
                });
            } else {
                spawn_active_index_background_retry(
                    client.clone(),
                    bound_workspace_id,
                    project_id,
                    folder_path.to_string(),
                    "search_preflight_remainder",
                    targeted_hints,
                    targeted_all_known,
                );
            }
            status.files_indexed = Some(result.files_indexed);
            status.elapsed_ms = Some(started.elapsed().as_millis() as u64);
        }
        Ok(Err(err)) => {
            status.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            status.error = Some(err.to_string());
            if !hold_active_index_ingest(project_id, folder_path, &err) {
                spawn_active_index_background_retry(
                    client.clone(),
                    bound_workspace_id,
                    project_id,
                    folder_path.to_string(),
                    "search_preflight_error",
                    targeted_hints,
                    targeted_all_known,
                );
            }
        }
        Err(_) => {
            status.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            status.timed_out = true;
            spawn_active_index_background_retry(
                client.clone(),
                bound_workspace_id,
                project_id,
                folder_path.to_string(),
                "search_preflight_timeout",
                targeted_hints,
                targeted_all_known,
            );
        }
    }

    status
}

fn active_index_ingest_holds() -> &'static Mutex<HashMap<(Uuid, String), Instant>> {
    ACTIVE_INDEX_INGEST_HOLDS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_index_ingest_held(project_id: Uuid, folder_path: &str) -> bool {
    let mut holds = active_index_ingest_holds()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (project_id, folder_path.to_string());
    match holds.get(&key) {
        Some(until) if *until > Instant::now() => true,
        Some(_) => {
            holds.remove(&key);
            false
        }
        None => false,
    }
}

/// Hold search-triggered ingest for a checkout after a failure that covers the
/// whole project. Returns whether a hold was set, in which case the caller
/// must not retry in the background either.
fn hold_active_index_ingest(project_id: Uuid, folder_path: &str, error: &Error) -> bool {
    let wait = match IngestFailure::classify(error) {
        IngestFailure::Denied | IngestFailure::Unauthorized | IngestFailure::OutOfCredits => {
            ACTIVE_INDEX_REFUSED_HOLD
        }
        IngestFailure::RateLimited { retry_after } => retry_after
            .map(Duration::from_secs)
            .unwrap_or(ACTIVE_INDEX_RATE_LIMIT_FALLBACK)
            .min(ACTIVE_INDEX_HOLD_MAX),
        IngestFailure::Transient => return false,
    };
    active_index_ingest_holds()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert((project_id, folder_path.to_string()), Instant::now() + wait);
    true
}

fn spawn_active_index_background_retry(
    client: ContextStreamClient,
    workspace_id: Uuid,
    project_id: Uuid,
    folder_path: String,
    origin: &'static str,
    targeted_hints: Option<Vec<DirtyFileHint>>,
    targeted_all_known: bool,
) {
    tokio::spawn(async move {
        if active_index_ingest_held(project_id, &folder_path) {
            return;
        }
        let Some(validated_workspace_id) = validated_checkout_content_workspace(
            &client,
            &folder_path,
            Some(workspace_id),
            project_id,
            origin,
        )
        .await
        else {
            return;
        };
        if targeted_hints.is_none() {
            let params = IngestLocalParams {
                path: folder_path.clone(),
                workspace_id: Some(validated_workspace_id),
                project_id: Some(project_id),
                force: Some(false),
                generate_editor_rules: None,
                include_media: None,
                max_files: Some(ACTIVE_INDEX_PREFLIGHT_MAX_FILES),
                background: Some(true),
                origin: Some(origin.to_string()),
                reroot: None,
                rebuild_unchanged: None,
            };
            let runtime = tokio::runtime::Handle::current();
            let blocking_result = tokio::task::spawn_blocking(move || {
                runtime.block_on(async move { client.ingest_local(params).await })
            })
            .await;
            match blocking_result {
                Ok(Ok(result))
                    if ContextStreamClient::ingest_scan_complete(&result)
                        && ContextStreamClient::ingest_result_committed(&result) =>
                {
                    ContextStreamClient::write_index_status(&folder_path, project_id);
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    hold_active_index_ingest(project_id, &folder_path, &err);
                    tracing::debug!(
                        error = %err,
                        path = %folder_path,
                        origin,
                        "active index background full repair failed"
                    )
                }
                Err(err) => tracing::debug!(
                    error = %err,
                    path = %folder_path,
                    origin,
                    "active index background blocking task failed"
                ),
            }
            return;
        }

        let hints = targeted_hints.expect("checked above");
        let mut offset = 0usize;
        let mut complete = targeted_all_known;
        while offset < hints.len() {
            let refs = hints[offset..].iter().collect::<Vec<_>>();
            let delta = targeted_local_delta(
                &folder_path,
                &refs,
                DRIFT_BACKGROUND_BATCH_MAX_FILES,
                DRIFT_BACKGROUND_BATCH_MAX_BYTES,
            );
            if delta.processed_hints == 0 {
                complete = false;
                break;
            }
            offset += delta.processed_hints;
            complete &= delta.rejected_paths == 0;
            if delta.files.is_empty() && delta.deleted_paths.is_empty() {
                continue;
            }
            let Some(batch_workspace_id) = validated_checkout_content_workspace(
                &client,
                &folder_path,
                Some(validated_workspace_id),
                project_id,
                origin,
            )
            .await
            else {
                return;
            };
            match client
                .ingest_files_from_hook(
                    project_id,
                    batch_workspace_id,
                    delta.files,
                    delta.deleted_paths,
                    true,
                    Some(origin),
                    Some(&folder_path),
                    false,
                    false,
                )
                .await
            {
                Ok(result) => {
                    complete &= result.committed && result.deferred_paths.is_empty();
                }
                Err(err) => {
                    hold_active_index_ingest(project_id, &folder_path, &err);
                    tracing::debug!(
                        error = %err,
                        path = %folder_path,
                        origin,
                        "active index background exact repair failed"
                    );
                    return;
                }
            }
        }
        complete &= offset == hints.len();
        if complete {
            ContextStreamClient::write_index_status(&folder_path, project_id);
        }
    });
}

fn normalize_search_root(path: Option<&str>) -> Option<String> {
    let path = path.map(str::trim).filter(|path| !path.is_empty())?;
    #[cfg(not(windows))]
    {
        let bytes = path.as_bytes();
        let is_windows_path = (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
            || path.starts_with("\\\\");
        if is_windows_path {
            // On the hosted remote (Linux), Windows paths can't be used for local
            // filesystem operations, but we still return them so API-side scope
            // resolution (project_id, workspace_id) works via the mappings file.
            // Local enrichment will gracefully skip when the path doesn't exist.
            return Some(path.to_string());
        }
    }
    let candidate = Path::new(path);
    candidate.parent()?;
    Some(path.to_string())
}

fn current_dir_search_root() -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let mut best: Option<(usize, usize, String)> = None;
    let repo_markers = [".git", "crates", "web", "migrations"];

    for ancestor in cwd.ancestors() {
        let Some(ancestor_str) = ancestor.to_str() else {
            continue;
        };
        let Some(normalized) = normalize_search_root(Some(ancestor_str)) else {
            continue;
        };
        let root = Path::new(&normalized);
        let marker_hits = repo_markers
            .iter()
            .filter(|marker| root.join(marker).exists())
            .count();
        if marker_hits < 2 {
            continue;
        }

        let depth = root.components().count();
        let score = (marker_hits, depth, normalized);
        if best
            .as_ref()
            .map(|(best_hits, best_depth, _)| {
                marker_hits > *best_hits || (marker_hits == *best_hits && depth > *best_depth)
            })
            .unwrap_or(true)
        {
            best = Some(score);
        }
    }

    best.map(|(_, _, normalized)| normalized)
}

/// The session's folder, when it is a checkout of the project being searched.
///
/// `session_project_id` is the project `init` resolved for that folder. On a
/// hosted gateway it is the only evidence: the local mapping and index cannot
/// be read there, and without it results were rooted at the project's stored
/// path, the folder of whichever machine first indexed it.
fn scoped_session_folder_path<'a>(
    session_folder_path: Option<&'a str>,
    session_folder_project_id: Option<Uuid>,
    session_project_id: Option<Uuid>,
    local_index_project_id: Option<Uuid>,
    target_project_id: Option<Uuid>,
    local_project_root: Option<&'a str>,
) -> Option<&'a str> {
    let session_path = session_folder_path?;
    let Some(target_project_id) = target_project_id else {
        return Some(session_path);
    };

    if session_folder_project_id == Some(target_project_id)
        || session_project_id == Some(target_project_id)
        || local_index_project_id == Some(target_project_id)
    {
        return Some(session_path);
    }

    if let Some(local_root) = local_project_root {
        if Path::new(session_path).starts_with(Path::new(local_root)) {
            return Some(session_path);
        }
    }

    None
}

/// The project's recorded path as a result root, only when this session holds a checkout of
/// the project or this process can read that folder. Searching another project from a session
/// elsewhere returns repository-relative paths: the recorded path belongs to whichever machine
/// first indexed the project, which may no longer exist, and an agent told a file is at a path
/// it cannot read falls back to grep.
fn cross_project_root<'a>(
    scoped_session_folder_path: Option<&str>,
    local_project_root: Option<&str>,
    project_path: Option<&'a str>,
) -> Option<&'a str> {
    let project_path = project_path?;
    if scoped_session_folder_path.is_some()
        || local_project_root.is_some()
        || mcp_client::local_folder_exists(Path::new(project_path))
    {
        Some(project_path)
    } else {
        None
    }
}

fn resolve_effective_folder_path(
    session_folder_path: Option<&str>,
    project_path: Option<&str>,
    local_index_root: Option<&str>,
    allow_current_dir_fallback: bool,
) -> Option<String> {
    let local_index_root = normalize_search_root(local_index_root);
    if local_index_root.is_some() {
        return local_index_root;
    }

    let session_folder_path = normalize_search_root(session_folder_path);
    let project_path = normalize_search_root(project_path);

    match (session_folder_path, project_path) {
        (Some(session), Some(project)) if Path::new(&session).starts_with(Path::new(&project)) => {
            Some(project)
        }
        (Some(session), _) => Some(session),
        (None, Some(project)) => Some(project),
        (None, None) if allow_current_dir_fallback => current_dir_search_root(),
        (None, None) => None,
    }
}

fn extract_collection_array(value: &Value) -> Option<&Vec<Value>> {
    if let Some(arr) = value.as_array() {
        return Some(arr);
    }

    let obj = value.as_object()?;
    for key in ["items", "results", "docs", "data"] {
        if key == "data" {
            if let Some(data) = obj.get("data").and_then(extract_collection_array) {
                return Some(data);
            }
            continue;
        }
        if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
            return Some(arr);
        }
    }

    None
}

async fn find_docs_fallback(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    candidate_project_ids: &[Option<Uuid>],
    query: &str,
    limit: Option<i64>,
) -> Option<(Vec<Value>, Option<Uuid>)> {
    let mut candidates: Vec<Option<Uuid>> = Vec::new();
    for project_id in candidate_project_ids {
        if !candidates.contains(project_id) {
            candidates.push(*project_id);
        }
    }

    let max_docs = limit.unwrap_or(20).clamp(1, 50) as usize;
    for candidate in candidates {
        let response = client
            .list_docs(
                workspace_id,
                candidate,
                None,
                None,
                Some(query.trim().to_string()),
                Some(max_docs as i64),
            )
            .await;
        let Ok(response) = response else {
            continue;
        };

        let Some(items) = extract_collection_array(&response) else {
            continue;
        };
        if items.is_empty() {
            continue;
        }
        return Some((items.iter().take(max_docs).cloned().collect(), candidate));
    }

    None
}

async fn expand_team_project_candidates(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    candidate_project_ids: &mut Vec<Option<Uuid>>,
) -> Option<String> {
    let workspace_id = workspace_id?;
    let Ok(projects) = client
        .list_projects(Some(workspace_id), Some(1), Some(100))
        .await
    else {
        return None;
    };

    let mut added = 0usize;
    for project in projects {
        if added >= TEAM_PROJECT_FALLBACK_LIMIT {
            break;
        }
        let candidate = Some(project.id);
        if candidate_project_ids.contains(&candidate) {
            continue;
        }
        candidate_project_ids.push(candidate);
        added += 1;
    }

    if added == 0 {
        None
    } else {
        Some(format!(
            "Team/cross-project query expanded fallback scope to {} additional workspace projects.",
            added
        ))
    }
}

/// Decide which mode to execute.
fn resolve_mode(
    input_mode: Option<&str>,
    query: &str,
    default_mode: Option<&str>,
) -> (SearchMode, bool, &'static str) {
    match input_mode.map(|m| m.trim().to_lowercase()) {
        Some(mode) if mode == "auto" => {
            let (resolved, reason) = recommend_search_mode(query, default_mode);
            (resolved, true, reason)
        }
        Some(mode) if !mode.is_empty() => {
            let resolved = SearchMode::from_str(&mode);
            (resolved, false, "Using explicit mode from input.")
        }
        _ => {
            let (resolved, reason) = recommend_search_mode(query, default_mode);
            (resolved, true, reason)
        }
    }
}

fn query_has_memory_intent(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    if [
        "past session",
        "previous session",
        "prior context",
        "saved guidance",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
    {
        return true;
    }

    let has_code_intent = query_has_code_intent(query);
    let strong_memory_terms = [
        "lesson",
        "lessons",
        "preference",
        "preferences",
        "memory",
        "memories",
        "remember",
        "remembered",
        "decision",
        "decisions",
        "runbook",
        "runbooks",
        "snapshot",
        "snapshots",
    ];
    let weak_memory_terms = ["doc", "docs", "spec", "adr", "rfc", "plan", "plans"];

    if strong_memory_terms
        .iter()
        .any(|term| contains_whole_word(&lower, term))
    {
        return true;
    }

    weak_memory_terms
        .iter()
        .any(|term| contains_whole_word(&lower, term))
        && !has_code_intent
}

fn contains_whole_word(haystack: &str, term: &str) -> bool {
    if term.is_empty() {
        return false;
    }
    if term.contains(' ') {
        return haystack.contains(term);
    }

    let bytes = haystack.as_bytes();
    let term_len = term.len();
    let mut start = 0usize;

    while let Some(idx) = haystack[start..].find(term) {
        let absolute = start + idx;
        let end = absolute + term_len;
        let prev_is_word = absolute > 0 && is_word_byte(bytes[absolute - 1]);
        let next_is_word = end < bytes.len() && is_word_byte(bytes[end]);
        if !prev_is_word && !next_is_word {
            return true;
        }
        start = absolute + 1;
    }

    false
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn query_has_code_intent(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    if lower.contains("src/")
        || lower.contains("crates/")
        || lower.contains(".rs")
        || lower.contains(".ts")
        || lower.contains(".tsx")
        || lower.contains(".js")
        || lower.contains(".py")
        || lower.contains("::")
    {
        return true;
    }

    let tokens: std::collections::HashSet<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();

    if [
        "function",
        "handler",
        "component",
        "module",
        "class",
        "symbol",
        "implementation",
        "implemented",
        "code",
        "file",
        "path",
        "ui",
        "dashboard",
        "tab",
        "tabs",
        "chip",
        "chips",
        "card",
        "cards",
        "header",
        "hero",
        "modal",
        "button",
        "buttons",
        "sidebar",
        "nav",
        "navigation",
        "page",
        "pages",
    ]
    .iter()
    .any(|term| tokens.contains(term))
    {
        return true;
    }

    // A query that is *shaped* like a code identifier — snake_case,
    // CamelCase/PascalCase, or a single bare token a human wouldn't type as
    // prose — is a code lookup even without an explicit keyword. This is the
    // dominant "find this symbol" case (e.g. `search_first_redirect_decision`,
    // `handleOAuth`). Without it, such queries fall through to memory-inclusive
    // ranking and surface docs/media noise instead of the code.
    query_is_identifier_shaped(query)
}

/// Heuristic: does the *whole* query read as a single code identifier rather
/// than natural language? True for snake_case (`fn_name`), CamelCase
/// (`SearchTool`), or a lone token with no prose markers. Deliberately
/// conservative — a multi-word phrase or a plain dictionary word (e.g.
/// `decisions`) returns false so memory-intent detection is not disturbed.
fn query_is_identifier_shaped(query: &str) -> bool {
    let trimmed = query.trim();
    // Single token only — any whitespace means it's a phrase, not an identifier.
    if trimmed.is_empty() || trimmed.split_whitespace().count() != 1 {
        return false;
    }
    // Must be made only of identifier characters.
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return false;
    }
    let has_underscore = trimmed.contains('_');
    let has_internal_camel = {
        let chars: Vec<char> = trimmed.chars().collect();
        chars.windows(2).any(|w| {
            (w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
                || (w[0].is_ascii_uppercase() && w[1].is_ascii_lowercase())
        })
    };
    // snake_case or CamelCase → clearly an identifier.
    has_underscore || has_internal_camel
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MemoryInclusionDecision {
    enabled: bool,
    reason: &'static str,
}

fn resolve_include_memory_decision(
    requested_mode: SearchMode,
    include_memory_override: Option<bool>,
    prefers_project_scope: bool,
    query: &str,
) -> MemoryInclusionDecision {
    if let Some(include_memory) = include_memory_override {
        return MemoryInclusionDecision {
            enabled: include_memory,
            reason: "explicit include_memory override",
        };
    }

    if query_has_memory_intent(query) {
        return MemoryInclusionDecision {
            enabled: true,
            reason: "query explicitly requests memory/docs/history context",
        };
    }

    if prefers_project_scope {
        return MemoryInclusionDecision {
            enabled: false,
            reason: "project-scoped code search defaults to code-only results",
        };
    }

    if matches!(
        requested_mode,
        SearchMode::Keyword | SearchMode::Pattern | SearchMode::Exhaustive | SearchMode::Refactor
    ) {
        return MemoryInclusionDecision {
            enabled: false,
            reason: "exact/code-oriented search mode defaults to code-only results",
        };
    }

    if query_has_code_intent(query) {
        return MemoryInclusionDecision {
            enabled: false,
            reason: "code intent suppresses memory noise",
        };
    }

    if matches!(
        requested_mode,
        SearchMode::Semantic | SearchMode::Hybrid | SearchMode::Team
    ) {
        return MemoryInclusionDecision {
            enabled: false,
            reason: "code search defaults to code-only results",
        };
    }

    MemoryInclusionDecision {
        enabled: false,
        reason: "memory disabled by default for this search mode",
    }
}

#[cfg(test)]
fn resolve_include_memory(
    requested_mode: SearchMode,
    include_memory_override: Option<bool>,
    prefers_project_scope: bool,
    query: &str,
) -> bool {
    resolve_include_memory_decision(
        requested_mode,
        include_memory_override,
        prefers_project_scope,
        query,
    )
    .enabled
}

/// The start of the error an exhaustive search with no project gets; the
/// gateway's tool-error class reads it as `scope_required`.
pub const EXHAUSTIVE_NEEDS_PROJECT: &str =
    "Exhaustive search scans one project, and none is set for this session.";

/// The project an exhaustive search with none in scope can use: the
/// workspace's only project. With several, or none, the error says what to
/// pass instead.
async fn exhaustive_project_fallback(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
) -> Result<(Uuid, String)> {
    const SHOWN: usize = 10;
    let page = client
        .list_projects_page(workspace_id, Some(1), Some(SHOWN as i64))
        .await?;
    // A server that leaves out the total is taken at its page.
    let total = page.total.unwrap_or(page.items.len() as i64);
    match page.items.as_slice() {
        [only] if total <= 1 => Ok((only.id, only.name.clone())),
        [] => Err(Error::Validation(format!(
            "{EXHAUSTIVE_NEEDS_PROJECT} This workspace has no projects yet: index a folder with \
             init(folder_path=\"...\") first, or search with mode=\"keyword\"."
        ))),
        projects => {
            // The call that sets the checkout's project comes first: given
            // the list first, an agent took its first project for its own.
            let mut message = format!(
                "{EXHAUSTIVE_NEEDS_PROJECT} In a code checkout, call \
                 init(folder_path=\"<the checkout's path>\") once and search again: it sets \
                 the checkout's project. To search another project, pass project_id, as in \
                 search(mode=\"exhaustive\", query=\"...\", project_id=\"<id>\"). Projects in \
                 this workspace, in no order:"
            );
            for project in projects.iter().take(SHOWN) {
                message.push_str(&format!("\n- {} ({})", project.name, project.id));
            }
            let more = total.saturating_sub(projects.len().min(SHOWN) as i64);
            if more > 0 {
                message.push_str(&format!(
                    "\n… and {more} more: project(action=\"list\") shows them all."
                ));
            }
            Err(Error::Validation(message))
        }
    }
}

fn is_not_found_error(err: &Error) -> bool {
    is_project_scope_error(err)
        || matches!(
            err,
            Error::Http {
                code: ErrorCode::NotFound,
                ..
            }
        )
}

fn is_access_denied_error(err: &Error) -> bool {
    matches!(
        err,
        Error::Http {
            code: ErrorCode::Forbidden | ErrorCode::Unauthorized,
            ..
        }
    )
}

fn extract_quoted_literal(query: &str) -> Option<String> {
    quoted_literal(query)
}

/// The text a symbol or keyword search sends: a quoted literal's text, else
/// the query as it is.
fn normalized_symbol_retry_query(query: &str) -> String {
    quoted_literal(query).unwrap_or_else(|| query.trim().to_string())
}

fn escape_regex_literal(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn append_note(existing: Option<String>, extra: &str) -> Option<String> {
    if let Some(current) = existing {
        Some(format!("{} {}", current, extra))
    } else {
        Some(extra.to_string())
    }
}

fn local_mapping_mismatch_note(local_project_id: Uuid, resolved_scope: &str, path: &str) -> String {
    let path = serde_json::to_string(path).expect("serializing a string cannot fail");
    format!(
        "Local index mapping for this folder points to project_id {local_project_id}; search resolved {resolved_scope}. Re-establish the exact checkout with init(folder_path={path}), then run project(action=\"index_status\") and project(action=\"index\"). If the response says requires_sync_bridge, repair the bridge while keeping hosted MCP configured."
    )
}

/// What an index-health recommendation says about refreshing. It never names a
/// path: the project's registered path can belong to a machine that no longer
/// exists, and a project with a remote is kept current by the server itself
/// (API migration 854), so there is nothing for the agent to re-run.
fn hosted_index_refresh_instruction(_path: &str) -> String {
    "ContextStream refreshes this project's index in the background; keep using search.".to_string()
}

/// The refresh to suggest when a search found nothing in an invalid scope: the
/// exact checkout when `path` is a folder this process can read, otherwise no
/// path at all (a project record's path may name a machine that is gone).
fn scope_refresh_instruction(path: &str) -> String {
    if mcp_client::local_folder_exists(Path::new(path)) {
        exact_checkout_refresh_instruction(path)
    } else {
        hosted_index_refresh_instruction(path)
    }
}

/// The exact-checkout refresh for a folder this process has just read (the
/// session's own checkout), never a path taken from the project record.
fn exact_checkout_refresh_instruction(path: &str) -> String {
    let path = serde_json::to_string(path).expect("serializing a string cannot fail");
    format!(
        "Re-establish the exact checkout with init(folder_path={path}), then run project(action=\"index\"). If the response says requires_sync_bridge, repair the bridge while keeping hosted MCP configured."
    )
}

fn push_fallback_stage(stages: &mut Vec<String>, stage: impl Into<String>) {
    let value = stage.into();
    if !stages.iter().any(|existing| existing == &value) {
        stages.push(value);
    }
}

/// Broad mode escalation is only appropriate for auto-selected natural-language
/// searches. Explicit modes, identifier queries, cursored searches, and symbol
/// anchors deliberately disable broad fallbacks so a healthy exact miss remains
/// authoritative instead of being replaced by unrelated BM25/semantic noise.
fn should_run_broad_mode_escalation(
    no_hits: bool,
    scope_invalid: bool,
    allow_broad_fallbacks: bool,
) -> bool {
    no_hits && !scope_invalid && allow_broad_fallbacks
}

#[derive(Debug, Clone, Serialize)]
struct LocalEnrichDiagnostic {
    kind: String,
    folder_path: String,
    detail: String,
}

impl LocalEnrichDiagnostic {
    fn new(kind: impl Into<String>, folder_path: &Path, detail: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            folder_path: folder_path.display().to_string(),
            detail: detail.into(),
        }
    }

    fn from_io_error(folder_path: &Path, operation: &str, err: std::io::Error) -> Self {
        let kind = match err.kind() {
            std::io::ErrorKind::NotFound => "missing_root",
            std::io::ErrorKind::PermissionDenied => "permission_denied",
            _ => "unreadable_root",
        };
        Self::new(kind, folder_path, format!("{} failed: {}", operation, err))
    }
}

#[derive(Debug, Clone, Default)]
struct LocalEnrichOutcome {
    results: Vec<mcp_types::api::SearchResult>,
    diagnostic: Option<LocalEnrichDiagnostic>,
}

impl LocalEnrichOutcome {
    fn from_results(results: Vec<mcp_types::api::SearchResult>) -> Self {
        Self {
            results,
            diagnostic: None,
        }
    }

    fn diagnostic(diagnostic: LocalEnrichDiagnostic) -> Self {
        Self {
            results: Vec::new(),
            diagnostic: Some(diagnostic),
        }
    }
}

// ============================================================================
// Graph-boosted search enrichment
// ============================================================================

/// A single graph enrichment entry showing where a component/type is used.
struct GraphEnrichmentEntry {
    component_name: String,
    used_by: Vec<String>,
}

/// Graph enrichment context appended to search results.
struct GraphEnrichment {
    entries: Vec<GraphEnrichmentEntry>,
}

/// Attempt to enrich search results with graph reverse-dependency data.
/// Returns None if graph is unavailable or no enrichment is found.
/// This is non-blocking and best-effort — search results are never degraded.
async fn try_graph_enrichment(
    client: &ContextStreamClient,
    result: &SearchResponse,
    project_id: Option<Uuid>,
) -> Option<GraphEnrichment> {
    let project_id = project_id?;

    // Extract unique file paths from top 3 results
    let file_paths: Vec<&str> = result
        .results
        .iter()
        .take(3)
        .filter_map(|r| r.file_path.as_deref())
        .collect();

    if file_paths.is_empty() {
        return None;
    }

    // Extract names to query — components (PascalCase) AND modules (any file stem)
    struct EnrichmentTarget {
        name: String,
        target_type: &'static str,
    }
    let mut targets: Vec<EnrichmentTarget> = Vec::new();
    let mut seen_names = std::collections::HashSet::new();

    for path in &file_paths {
        let p = Path::new(path);
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            if stem == "index" || stem == "mod" || stem == "lib" {
                continue;
            }
            if seen_names.contains(stem) {
                continue;
            }
            seen_names.insert(stem.to_string());

            if stem.starts_with(|c: char| c.is_uppercase()) {
                // PascalCase → likely component, also try as module
                targets.push(EnrichmentTarget {
                    name: stem.to_string(),
                    target_type: "component",
                });
            }
            // Always query as module for dependency info
            targets.push(EnrichmentTarget {
                name: path.to_string(),
                target_type: "module",
            });
        }
    }

    if targets.is_empty() {
        return None;
    }

    // Query graph targets concurrently. These are independent lookups, so
    // broad searches should pay the slowest call rather than the sum of four.
    let entry_futures = targets.into_iter().take(4).map(|target| async move {
        match target.target_type {
            "component" => {
                if let Ok(result) = client
                    .graph_usages(&target.name, "component", Some(project_id), Some(10))
                    .await
                {
                    if let Some(usages) = result.get("usages").and_then(|v| v.as_array()) {
                        if !usages.is_empty() {
                            let used_by: Vec<String> = usages
                                .iter()
                                .take(5)
                                .filter_map(|u| {
                                    u.get("file_path")
                                        .and_then(|v| v.as_str())
                                        .map(|s| format!("`{}`", s))
                                })
                                .collect();

                            if !used_by.is_empty() {
                                return Some(GraphEnrichmentEntry {
                                    component_name: target.name.clone(),
                                    used_by,
                                });
                            }
                        }
                    }
                }
            }
            "module" => {
                let dep_params = GraphDependenciesParams {
                    target: GraphTarget {
                        target_type: "module".to_string(),
                        id: None,
                        path: Some(target.name.clone()),
                    },
                    workspace_id: None,
                    project_id: Some(project_id),
                    max_depth: Some(1),
                    include_transitive: Some(false),
                };
                match client.graph_dependencies(dep_params).await {
                    Ok(result) => {
                        if let Some(deps) = result.get("dependencies").and_then(|v| v.as_array()) {
                            let dep_paths: Vec<String> = deps
                                .iter()
                                .take(5)
                                .filter_map(|d| {
                                    d.get("target")
                                        .and_then(|t| t.get("path").or_else(|| t.get("file_path")))
                                        .and_then(|v| v.as_str())
                                        .map(|s| format!("`{}`", s))
                                })
                                .collect();

                            if !dep_paths.is_empty() {
                                // Extract just the filename for the label
                                let label = Path::new(&target.name)
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or(&target.name);
                                return Some(GraphEnrichmentEntry {
                                    component_name: format!("{} (deps)", label),
                                    used_by: dep_paths,
                                });
                            }
                        }
                    }
                    Err(_) => {
                        // Graph not available — silently skip
                    }
                }
            }
            _ => {}
        }
        None
    });
    let entries: Vec<GraphEnrichmentEntry> = futures::future::join_all(entry_futures)
        .await
        .into_iter()
        .flatten()
        .collect();

    if entries.is_empty() {
        None
    } else {
        Some(GraphEnrichment { entries })
    }
}

fn normalize_response(mut response: SearchResponse) -> SearchResponse {
    response.normalize_compact_formats();
    response
}

async fn execute_api_search_attempt(
    client: &ContextStreamClient,
    mode: SearchMode,
    params: SearchParams,
) -> Result<SearchResponse> {
    let response = match mode {
        SearchMode::Hybrid => client.search_hybrid(params).await?,
        SearchMode::Semantic => client.search_semantic(params).await?,
        SearchMode::Keyword => client.search_keyword(params).await?,
        SearchMode::Pattern => client.search_pattern(params).await?,
        SearchMode::Exhaustive => client.search_exhaustive(params).await?,
        SearchMode::Refactor => client.search_refactor(params).await?,
        SearchMode::Team => client.search_team(params).await?,
        SearchMode::Crawl => client.search_crawl(params).await?,
        SearchMode::Auto | SearchMode::Guided | SearchMode::Fuzzy | SearchMode::Vector => {
            return Err(Error::Validation(format!(
                "{} is not a direct API search attempt mode",
                mode.as_str()
            )));
        }
    };
    Ok(normalize_response(response))
}

fn scope_remediation_note(response: &SearchResponse) -> Option<String> {
    if response.scope_is_valid() {
        return None;
    }

    if let Some(remediation) = response.scope_remediation.as_ref() {
        let requested = remediation
            .requested_scope
            .as_deref()
            .unwrap_or("unknown_scope");
        let resolved = remediation.resolved_scope.as_deref().unwrap_or("none");
        let reason = remediation
            .reason
            .as_deref()
            .or(response.scope_reason.as_deref())
            .unwrap_or("invalid_scope");
        return Some(format!(
            "Requested scope was invalid (reason: `{}`). Requested `{}`, resolved `{}`.",
            reason, requested, resolved
        ));
    }

    Some(format!(
        "Requested scope was invalid (reason: `{}`).",
        response.scope_reason.as_deref().unwrap_or("invalid_scope")
    ))
}

fn normalize_path_fallback_candidate(value: &str) -> String {
    let normalized = strip_trailing_line_suffix(&value.replace('\\', "/"));
    normalized.trim().to_lowercase()
}

fn normalize_paths_output_key(value: &str) -> String {
    let normalized = strip_trailing_line_suffix(&value.replace('\\', "/"));
    crate::domains::scope::repo_relative_suffix(&normalized)
        .map(|path| path.to_string_lossy().replace('\\', "/").to_lowercase())
        .unwrap_or_else(|| normalized.trim().to_lowercase())
}

fn path_fallback_result_matches_hint(
    item: &mcp_types::api::SearchResult,
    hint: &PathQueryHint,
) -> bool {
    let hint_path = hint.normalized_path.to_lowercase();
    let hint_basename = hint.basename.to_lowercase();

    [
        item.file_path.as_deref(),
        item.location.as_deref(),
        item.breadcrumb.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(normalize_path_fallback_candidate)
    .any(|candidate| {
        candidate == hint_path
            || candidate.contains(&hint_path)
            || candidate == hint_basename
            || candidate.ends_with(&format!("/{}", hint_basename))
    })
}

fn path_fallback_response_matches_hint(response: &SearchResponse, hint: &PathQueryHint) -> bool {
    response
        .results
        .iter()
        .any(|item| path_fallback_result_matches_hint(item, hint))
}

async fn try_path_aware_fallbacks(
    client: &ContextStreamClient,
    params: &SearchParams,
    original_query: &str,
) -> Option<(SearchResponse, SearchMode, &'static str)> {
    let hint = path_query_hint(original_query)?;
    let mut attempts: Vec<(SearchMode, SearchParams, &'static str)> = Vec::new();
    let mut seen = HashSet::new();
    let mut push_attempt = |mode: SearchMode, query: String, note: &'static str| {
        if query.trim().is_empty() {
            return;
        }
        let key = format!("{}::{}", mode.as_str(), query);
        if !seen.insert(key) {
            return;
        }
        let mut next = params.clone();
        next.query = query;
        attempts.push((mode, next, note));
    };

    push_attempt(
        SearchMode::Keyword,
        format!("\"{}\"", hint.normalized_path),
        "Path-aware fallback: retried keyword search with an exact quoted path.",
    );
    push_attempt(
        SearchMode::Keyword,
        hint.normalized_path.clone(),
        "Path-aware fallback: retried keyword search using normalized file path.",
    );
    push_attempt(
        SearchMode::Pattern,
        escape_regex_literal(&hint.normalized_path),
        "Path-aware fallback: retried literal pattern search on normalized file path.",
    );
    if hint.basename != hint.normalized_path {
        push_attempt(
            SearchMode::Keyword,
            hint.basename.clone(),
            "Path-aware fallback: retried keyword search using file basename.",
        );
    }

    for (mode, next_params, note) in attempts {
        if let Ok(attempt) = execute_api_search_attempt(client, mode, next_params).await {
            if !attempt.results.is_empty() && path_fallback_response_matches_hint(&attempt, &hint) {
                return Some((attempt, mode, note));
            }
        }
    }

    None
}

/// Short words for why the API keeps a file for exact search only (no chunks or
/// semantic vectors): minified or generated bundles.
pub(crate) fn exact_search_only_label(reason: &str) -> &'static str {
    match reason {
        "minified_long_lines" | "minified_low_whitespace" | "minified_name" => "minified bundle",
        "bundle_name" => "bundle",
        "compiled_dart" => "compiled Dart bundle",
        "bundler_chunk" => "bundler chunk",
        "source_map" => "source map",
        "build_output_with_source_map" => "build output",
        _ => "generated file",
    }
}

/// Format a single search result as a compact one-liner for display.
fn format_result_line(
    index: usize,
    item: &mcp_types::api::SearchResult,
    show_content: bool,
) -> String {
    let file_path = item.file_path.as_deref().unwrap_or("");
    let start_line = item.start_line.or_else(|| {
        item.metadata
            .as_ref()
            .and_then(|m| m.get("start_line"))
            .and_then(|v| v.as_i64())
    });
    let location = if !file_path.is_empty() {
        match start_line {
            // Lines are 1-based: line 0 is the file-level summary record.
            Some(line) if line > 0 => format!("{}:{}", file_path, line),
            Some(_) => format!("{} (file-level match)", file_path),
            None => file_path.to_string(),
        }
    } else {
        // A pathless hit must still render a usable reference — never a
        // degenerate ":0" from an empty path formatted with a line number.
        item.location
            .as_deref()
            .filter(|loc| !loc.starts_with(':') && !loc.trim().is_empty())
            .or(item.breadcrumb.as_deref())
            .or(item.title.as_deref())
            .unwrap_or("Result")
            .to_string()
    };

    // Label non-code hits (media/docs/memory) so they can't masquerade as
    // source files in agent output.
    let metadata_kind = item.metadata.as_ref().and_then(|m| {
        m.get("point_type")
            .or_else(|| m.get("content_type"))
            .or_else(|| m.get("chunk_type"))
            .and_then(|v| v.as_str())
    });
    let kind_tag = match metadata_kind {
        Some("image") | Some("video") | Some("audio") => "[media] ",
        Some("document") => "[doc] ",
        Some("memory_event") => "[memory] ",
        Some("knowledge_node") => "[node] ",
        // A memory row whose metadata names no kind says it in its breadcrumb,
        // or, in a minimal answer, in its `memory://` location.
        _ => match memory_row_kind(item) {
            Some("knowledge_node") => "[node] ",
            Some(_) => "[memory] ",
            None => "",
        },
    };

    let language = item.language.as_deref().or_else(|| {
        item.metadata
            .as_ref()
            .and_then(|m| m.get("language"))
            .and_then(|v| v.as_str())
    });
    let lang_tag = language.map(|l| format!(" [{}]", l)).unwrap_or_default();

    let score_str = item
        .score
        .map(|s| format!(" {}%", (s * 100.0).round() as i64))
        .unwrap_or_default();

    // A hit from a minified or generated bundle: found by its exact text, the file has no
    // semantic vectors (API: metadata.exact_search_only = reason).
    let exact_only_tag = item
        .metadata
        .as_ref()
        .and_then(|m| m.get("exact_search_only"))
        .and_then(|v| v.as_str())
        .map(|reason| format!(" (exact-search only: {})", exact_search_only_label(reason)))
        .unwrap_or_default();

    let mut line = format!(
        "{}. {}{}{}{}{}",
        index, kind_tag, location, lang_tag, score_str, exact_only_tag
    );
    let mut preview_lines = String::new();
    if show_content {
        if let Some(content) = item.content.as_deref() {
            let trimmed = content.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("File: ") {
                // Show a compact content preview (first ~3 lines, max 300 chars)
                preview_lines.push_str("   ");
                preview_lines.push_str(&code_preview(trimmed).replace('\n', "\n   "));
                preview_lines.push('\n');
            }
        }
    }
    // A row's identical copies are its last line, after its code; a row
    // without its code says them on its place line. Never where its code
    // would start.
    match duplicate_locations_text_line(item, show_content) {
        Some(duplicates) if !preview_lines.is_empty() => {
            line.push('\n');
            line.push_str(&preview_lines);
            line.push_str(&duplicates);
        }
        Some(duplicates) => {
            line.push_str(&format!(" ({})\n", duplicates.trim()));
        }
        None => {
            line.push('\n');
            line.push_str(&preview_lines);
        }
    }

    line
}

/// The most of a matching line an exact-text row shows, in characters, after
/// its indentation is trimmed; a longer line is cut and ends in `…`. The
/// API's `minimal` rows send a line's first 100 characters, so this cuts only
/// the longer lines of other rows (a keyword row's line can hold up to 400).
/// See [`EXACT_TEXT_FIRST_PAGE_ROWS`] for how 50 such rows fit the budget.
const EXACT_LINE_TEXT_MAX_CHARS: usize = 120;

/// Whether the API built a ranked row as one matching line of a file (its
/// literal check adds the files a ranking missed as such rows).
fn is_literal_line_row(item: &mcp_types::api::SearchResult) -> bool {
    item.metadata
        .as_ref()
        .and_then(|metadata| metadata.get("match_type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| {
            matches!(
                kind,
                "exact_literal"
                    | "exact_literal_ignoring_case"
                    | "literal_fragment"
                    | "literal_fragment_ignoring_case"
            )
        })
}

/// An exact-text row as `git grep -n` prints it: `N. path:line  <the line>`.
/// `plain` (exhaustive and refactor rows) leaves out the score and the
/// language, which tell such rows nothing; a keyword or pattern row keeps
/// them. `None` when the row has no line number or its text is not one line.
fn format_exact_line_row(
    index: usize,
    item: &mcp_types::api::SearchResult,
    plain: bool,
) -> Option<String> {
    item.start_line.filter(|line| *line > 0)?;
    // The row's text, already shaped by the step that verified it: for an
    // exhaustive or refactor row (`plain`) the bounded `snippet`, else the
    // row's content.
    let (first, second) = if plain {
        (item.snippet.as_deref(), item.content.as_deref())
    } else {
        (item.content.as_deref(), item.snippet.as_deref())
    };
    let text = first
        .filter(|text| !text.trim().is_empty())
        .or(second.filter(|_| !plain))
        .map(str::trim)
        .filter(|text| !text.is_empty() && !text.contains('\n'))
        .map(str::to_string);
    if text.is_none() && !plain {
        return None;
    }
    let head = if plain {
        let mut bare = item.clone();
        bare.score = None;
        bare.language = None;
        if let Some(Value::Object(metadata)) = bare.metadata.as_mut() {
            metadata.remove("language");
        }
        format_result_line(index, &bare, false)
    } else {
        format_result_line(index, item, false)
    };
    let Some(text) = text else {
        // An exact-text row whose text is not its line is its place.
        return Some(head);
    };
    let end = head.find('\n').unwrap_or(head.len());
    Some(format!("{}  {}{}", &head[..end], text, &head[end..]))
}

/// The literal text a keyword answer matched, and whether a row's match
/// ignored case (the answer, or the row, says so).
fn keyword_literal(
    result: &SearchResponse,
    row: &mcp_types::api::SearchResult,
) -> Option<(String, bool)> {
    let literal = result.literal_match.as_ref()?;
    let text = literal.get("text").and_then(Value::as_str)?.to_string();
    let ignoring_case = literal.get("case_sensitive").and_then(Value::as_bool) == Some(false)
        || row
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("literal_match"))
            .and_then(Value::as_str)
            == Some("ignoring_case");
    Some((text, ignoring_case))
}

/// A keyword row the API built as one matching line keeps its `content`, as
/// the API sent it, only when the tool verifies on it the literal text the
/// answer matched; otherwise it has no text, in either half of the answer.
/// An answer with no account of a literal check gives nothing to check
/// against: its rows are left as the API sent them, as are ranked chunk rows.
fn keep_verified_keyword_line_texts(result: &mut SearchResponse) {
    let verdicts: Vec<bool> = result
        .results
        .iter()
        .map(|row| {
            if is_memory_result(row) || !is_literal_line_row(row) {
                return true;
            }
            let Some(content) = row.content.as_deref() else {
                return true;
            };
            // No account of a literal check: nothing to check the row
            // against, so it stays as the API sent it.
            let Some((text, ignoring_case)) = keyword_literal(result, row) else {
                return true;
            };
            api_line_text(content, false)
                .is_some_and(|(line, _, _)| exhaustive_line_holds_text(&line, &text, ignoring_case))
        })
        .collect();
    for (row, verified) in result.results.iter_mut().zip(verdicts) {
        if !verified {
            row.content = None;
        }
    }
}

/// A keyword row the API built as one matching line, as a grep row: the
/// verified line, or the part of it around the match when it is longer than
/// the row bound (`…` on each side cut). `None` when the row's line does not
/// hold the literal text.
fn format_verified_keyword_line_row(
    index: usize,
    item: &mcp_types::api::SearchResult,
    result: &SearchResponse,
) -> Option<String> {
    let (needle, ignoring_case) = keyword_literal(result, item)?;
    let (line, start_cut, end_cut) = api_line_text(item.content.as_deref()?, false)?;
    let haystack = if ignoring_case {
        line.to_lowercase()
    } else {
        line.clone()
    };
    let needle = if ignoring_case {
        needle.to_lowercase()
    } else {
        needle
    };
    let at = haystack.find(&needle).filter(|_| !needle.is_empty())?;
    // The window, in characters, around the match.
    let chars: Vec<char> = line.chars().collect();
    let first = haystack[..at].chars().count().min(chars.len());
    let width = needle.chars().count();
    let max = EXACT_LINE_TEXT_MAX_CHARS;
    let (from, to) = if chars.len() <= max {
        (0, chars.len())
    } else {
        let before = max.saturating_sub(width) / 2;
        let from = first
            .saturating_sub(before)
            .min(chars.len().saturating_sub(max));
        (from, (from + max).min(chars.len()))
    };
    let window: String = chars[from..to].iter().collect();
    let mut verified = item.clone();
    verified.content = Some(shown_line(
        window.trim(),
        start_cut || from > 0,
        end_cut || to < chars.len(),
    ));
    verified.snippet = None;
    format_exact_line_row(index, &verified, false)
}

/// What the first line of an exact-text answer that does not hold every row
/// adds: the offset and limit of the next call. It asks for no more than one
/// answer carries ([`EXACT_TEXT_FIRST_PAGE_ROWS`]), so the rest comes in one
/// call only when it is that many or fewer, and the line says which. Only an
/// answer whose total is exact says how many are left: a lower bound says
/// at least that many, and a page lane says only that more rows may follow.
fn exact_rows_rest_clause(lane: AnswerLane, total: i64, next: i64) -> Option<String> {
    let rest = total - next;
    if next <= 0 {
        return None;
    }
    let most = EXACT_TEXT_FIRST_PAGE_ROWS;
    match lane {
        AnswerLane::Page { .. } => Some(format!("More rows may follow: offset={next}.")),
        _ if rest <= 0 => None,
        _ if count_is_lower_bound(lane) => Some(format!(
            "At least {rest} more: offset={next}, limit={most}."
        )),
        _ if rest <= most => Some(format!("The other {rest}: offset={next}, limit={rest}.")),
        _ => Some(format!(
            "The next {most} of the other {rest}: offset={next}, limit={most}."
        )),
    }
}

fn normalize_paths_output(result: &mut SearchResponse) {
    // One entry per file of each project: two projects can hold a file of
    // the same name. Whose project a path is from and whether the server
    // checked it are captured here, before the rows become paths.
    let mut seen = HashSet::new();
    let mut entries: Vec<(String, Option<String>, bool)> = Vec::new();

    for item in &result.results {
        if let Some(path) = item.file_path.as_deref() {
            let trimmed = path.trim();
            if trimmed.is_empty() {
                continue;
            }
            let project = result_row_project_id(item).map(str::to_string);
            let key = (
                project.clone().unwrap_or_default().to_ascii_lowercase(),
                normalize_paths_output_key(trimmed),
            );
            let unchecked = row_is_regex_unchecked(item);
            if seen.insert(key.clone()) {
                entries.push((trimmed.to_string(), project, unchecked));
            } else if unchecked {
                // A file is unchecked when one of its rows is.
                if let Some(entry) = entries.iter_mut().find(|(path, entry_project, _)| {
                    (
                        entry_project
                            .clone()
                            .unwrap_or_default()
                            .to_ascii_lowercase(),
                        normalize_paths_output_key(path),
                    ) == key
                }) {
                    entry.2 = true;
                }
            }
        }
    }

    for path in &result.paths {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = (String::new(), normalize_paths_output_key(trimmed));
        let known = entries
            .iter()
            .any(|(entry, _, _)| normalize_paths_output_key(entry) == key.1);
        if !known && seen.insert(key) {
            entries.push((trimmed.to_string(), None, false));
        }
    }

    if entries.is_empty() {
        return;
    }

    result.paths = entries.iter().map(|(path, _, _)| path.clone()).collect();
    result.results = entries
        .into_iter()
        .map(|(path, project_id, unchecked)| SearchResult {
            id: path.clone(),
            file_path: Some(path.clone()),
            location: Some(path),
            project_id,
            metadata: unchecked.then(|| serde_json::json!({"literal_verified": false})),
            ..SearchResult::default()
        })
        .collect();
    result.total = Some(result.paths.len() as i64);
    result.count = Some(result.paths.len() as i64);
}

/// The answer as the verbose text shows it after its rows: the settled
/// result, without the rows' page tags. In a line-row answer a linked
/// workspace's rows are places there too.
fn verbose_results_dump(result: &SearchResponse, line_rows: bool) -> Option<String> {
    let mut value = serde_json::to_value(result).ok()?;
    strip_api_row_tags(&mut value);
    if line_rows {
        linked_rows_as_places(&mut value);
    }
    Some(value.to_string())
}

/// The linked workspaces' rows of an answer (`linked_results`) as places:
/// each keeps where it is and whose it is, and no text.
fn linked_rows_as_places(answer: &mut Value) {
    const PLACE: &[&str] = &[
        "id",
        "file_path",
        "location",
        "start_line",
        "end_line",
        "project_id",
        "workspace_id",
        "workspace_name",
        "project_name",
        "score",
        "language",
    ];
    const WHOSE: &[&str] = &[
        "linked",
        "workspace_id",
        "workspace_name",
        "project_id",
        "project_name",
        "literal_match",
        "literal_verified",
    ];
    let Some(rows) = answer
        .get_mut("linked_results")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for row in rows {
        let Some(object) = row.as_object_mut() else {
            continue;
        };
        let metadata = object.remove("metadata");
        object.retain(|key, _| PLACE.contains(&key.as_str()));
        if let Some(Value::Object(mut metadata)) = metadata {
            metadata.retain(|key, _| WHOSE.contains(&key.as_str()));
            object.insert("metadata".to_string(), Value::Object(metadata));
        }
    }
}

/// A `paths` answer of line rows: the API's paths as it sent them. When it
/// sent rows instead, each row's path once, in the order of its first row
/// (refactor sends usage lines in rank order, so a file's rows need not
/// follow each other); the rows, the total and the count stay the API's.
fn line_rows_paths_output(result: &mut SearchResponse) {
    if !result.paths.is_empty() {
        return;
    }
    let mut seen = HashSet::new();
    let mut paths: Vec<String> = Vec::new();
    for path in result
        .results
        .iter()
        .filter_map(|row| row.file_path.as_deref())
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        if seen.insert(path) {
            paths.push(path.to_string());
        }
    }
    result.paths = paths;
}

/// What a path of a `paths` answer carries beyond its name: the project it
/// is from when that is not the searched one, and that the server did not
/// check it. `rows` are the answer's rows, one per path in order.
fn strict_path_notes(rows: &[Value], searched_project: Option<&str>) -> Vec<Value> {
    rows.iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let path = row.get("file_path").and_then(Value::as_str)?;
            let project = row
                .get("project_id")
                .and_then(Value::as_str)
                .filter(|project| searched_project != Some(*project));
            let unverified = row_check(row.get("metadata")) == RowCheck::Unchecked;
            if project.is_none() && !unverified {
                return None;
            }
            let mut note = serde_json::Map::new();
            note.insert("path".to_string(), Value::from(path));
            note.insert("index".to_string(), Value::from(index as u64));
            if let Some(project) = project {
                note.insert("project_id".to_string(), Value::from(project));
            }
            if unverified {
                note.insert("unverified".to_string(), Value::Bool(true));
            }
            Some(Value::Object(note))
        })
        .collect()
}

fn is_memory_result(item: &mcp_types::api::SearchResult) -> bool {
    memory_row_kind(item).is_some()
}

/// The kind a text starts with: `memory_event` or `knowledge_node`.
fn memory_kind_prefix(text: &str) -> Option<&'static str> {
    if text.starts_with("memory_event") {
        Some("memory_event")
    } else if text.starts_with("knowledge_node") {
        Some("knowledge_node")
    } else {
        None
    }
}

/// The kind of memory row `item` is, from its breadcrumb (`memory_event >
/// decision`), or from its `memory://<kind>/<id>` location when it has no
/// breadcrumb, as a minimal answer's rows have none; a `memory://` location of
/// any other kind is a memory event. None for any other row, and for every
/// row with a file path: a memory row has none, while a code row's breadcrumb
/// is its path, which may start with a folder named `memory_events/`.
fn memory_row_kind(item: &mcp_types::api::SearchResult) -> Option<&'static str> {
    if item
        .file_path
        .as_deref()
        .is_some_and(|path| !path.trim().is_empty())
    {
        return None;
    }
    if let Some(kind) = item.breadcrumb.as_deref().and_then(memory_kind_prefix) {
        return Some(kind);
    }
    let rest = item.location.as_deref()?.trim().strip_prefix("memory://")?;
    Some(memory_kind_prefix(rest).unwrap_or("memory_event"))
}

/// The part of `path` inside the checkout at `root`, which is all the
/// artifact and noise checks may read: where a checkout lives (say
/// `/home/me/build/app`, or `/build/lanes/...` on a lane host) says nothing
/// about its files. A relative path is inside already. An absolute path
/// outside `root`, or with no root known, keeps only its file name.
fn path_inside_checkout(path: &str, root: Option<&Path>) -> String {
    let normalized = path.trim().replace('\\', "/");
    let candidate = Path::new(&normalized);
    if !candidate.is_absolute() {
        return path.to_string();
    }
    if let Some(inside) = root.and_then(|root| candidate.strip_prefix(root).ok()) {
        return inside.to_string_lossy().into_owned();
    }
    candidate
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_symbol_noise_path(path: &str, root: Option<&Path>) -> bool {
    let normalized = path_inside_checkout(path, root)
        .to_lowercase()
        .replace('\\', "/");
    SYMBOL_NOISE_PATH_TERMS
        .iter()
        .any(|term| normalized.contains(term))
}

/// [`is_artifact_like_path`] for a path that may be absolute: only the part
/// inside the checkout at `root` counts.
fn is_artifact_like_path_in(path: &str, root: Option<&Path>) -> bool {
    is_artifact_like_path(&path_inside_checkout(path, root))
}

fn is_artifact_like_path(path: &str) -> bool {
    let normalized = path.to_lowercase().replace('\\', "/");
    normalized.starts_with(".next/")
        || normalized.starts_with(".next.bak")
        || normalized.contains("/.next/")
        || normalized.contains("/.next.bak")
        || normalized.contains("/node_modules/")
        || normalized.contains("/dist/")
        || normalized.contains("/build/")
        || normalized.contains("/target/")
        || normalized.contains("/coverage/")
        || normalized.ends_with(".js.map")
        || normalized.ends_with(".css.map")
        || normalized.ends_with(".d.ts.map")
        || normalized.ends_with(".min.js")
        || normalized.starts_with("archives-ignore/")
        || normalized.contains("/archives-ignore/")
        || (normalized.starts_with("archives-") && normalized.contains("/tasks/"))
}

fn result_has_artifact_like_path(item: &mcp_types::api::SearchResult, root: Option<&Path>) -> bool {
    [
        item.file_path.as_deref(),
        item.location.as_deref(),
        item.breadcrumb.as_deref(),
        item.title.as_deref(),
        Some(item.id.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .any(|value| is_artifact_like_path_in(value, root))
}

fn query_explicitly_targets_artifacts(query: &str) -> bool {
    let lower = query.to_lowercase();
    lower.contains(".map")
        || lower.contains("source map")
        || lower.contains("sourcemap")
        || lower.contains("node_modules")
        || lower.contains(".next")
        || lower.contains("dist/")
        || lower.contains("build/")
        || lower.contains("coverage")
}

fn should_filter_artifact_paths(requested_mode: SearchMode, query: &str) -> bool {
    !matches!(requested_mode, SearchMode::Exhaustive | SearchMode::Keyword)
        && !query_explicitly_targets_artifacts(query)
}

/// Drop rows from build output (`dist/`, `.min.js`, sourcemaps) that nothing
/// vouches for, and return how many went. Exact modes keep every row, and in
/// any mode a row the server verified to contain the text stays: those files
/// are exact-search only, so an exact hit there is the answer, and hiding it
/// would turn a found literal into a "not found".
fn suppress_artifact_rows(
    result: &mut SearchResponse,
    requested_mode: SearchMode,
    query: &str,
    root: Option<&Path>,
) -> usize {
    if result.results.is_empty() || !should_filter_artifact_paths(requested_mode, query) {
        return 0;
    }
    let before = result.results.len();
    result
        .results
        .retain(|item| result_has_literal_hit(item) || !result_has_artifact_like_path(item, root));
    let removed = before - result.results.len();
    if removed > 0 {
        result.total = Some(result.results.len() as i64);
    }
    removed
}

fn result_has_literal_hit(item: &mcp_types::api::SearchResult) -> bool {
    matches!(
        item.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("literal_match"))
            .and_then(Value::as_str),
        Some("exact" | "ignoring_case" | "fragment")
    )
}

fn is_compact_paths_response(response: &SearchResponse) -> bool {
    !response.paths.is_empty()
}

fn result_has_rerank_evidence(item: &mcp_types::api::SearchResult) -> bool {
    item.score.is_some()
        || item
            .content
            .as_deref()
            .is_some_and(|content| !content.trim().is_empty())
}

fn has_client_rerank_evidence(response: &SearchResponse) -> bool {
    !is_compact_paths_response(response) || response.results.iter().any(result_has_rerank_evidence)
}

fn apply_symbol_anchor_rerank(
    response: &mut SearchResponse,
    query: &str,
    root: Option<&Path>,
) -> Option<String> {
    // `paths` responses carry the server's authoritative file order but omit
    // snippets and scores. Re-ranking their synthetic result rows from path
    // tokens alone can promote a usage file over the exact definition. Fresh
    // local rows still carry content/score evidence and may override stale
    // server ordering.
    if !has_client_rerank_evidence(response) || response.results.len() < 2 {
        return None;
    }
    let compact_paths = is_compact_paths_response(response);
    if classify_query(query) == QueryKind::Sentence {
        return None;
    }
    let normalized_query = normalized_symbol_retry_query(query);
    if !looks_like_symbol_anchor_query(query) && !is_identifier_query(&normalized_query) {
        return None;
    }

    let anchors = extract_symbol_anchor_terms(&normalized_query);
    if anchors.is_empty() {
        return None;
    }

    let mut rows: Vec<(usize, bool, bool, mcp_types::api::SearchResult)> = response
        .results
        .drain(..)
        .enumerate()
        .map(|(idx, item)| {
            let row_has_evidence = !compact_paths || result_has_rerank_evidence(&item);
            let anchor_match = row_has_evidence && result_matches_symbol_anchors(&item, &anchors);
            let path_noise = !compact_paths
                && item
                    .file_path
                    .as_deref()
                    .map(|path| is_symbol_noise_path(path, root))
                    .unwrap_or(false)
                && !anchor_match;
            (idx, anchor_match, path_noise, item)
        })
        .collect();

    let anchor_hits = rows.iter().filter(|(_, hit, _, _)| *hit).count();
    if anchor_hits == 0 {
        response.results = rows.into_iter().map(|(_, _, _, item)| item).collect();
        return None;
    }

    let noisy_rows = rows.iter().filter(|(_, _, noisy, _)| *noisy).count();
    rows.sort_by(|a, b| {
        b.1.cmp(&a.1) // anchor matches first
            .then_with(|| a.2.cmp(&b.2)) // then non-noisy paths
            .then_with(|| a.0.cmp(&b.0)) // stable original order
    });

    let reordered = rows
        .iter()
        .enumerate()
        .any(|(new_idx, (old_idx, _, _, _))| *old_idx != new_idx);
    response.results = rows.into_iter().map(|(_, _, _, item)| item).collect();

    if !reordered {
        return None;
    }

    Some(format!(
        "Symbol/identifier rerank prioritized {} exact anchor match(es) and demoted {} likely artifact/doc path result(s).",
        anchor_hits, noisy_rows
    ))
}

/// Whether the server's literal check found the whole query as it is
/// written: it says so, or the text it names is the query. A fragment of
/// the query that was found is not the query.
fn whole_query_found_literally(query: &str, result: &SearchResponse) -> bool {
    result.literal_match.as_ref().is_some_and(|literal| {
        if literal.get("found").and_then(Value::as_bool) != Some(true) {
            return false;
        }
        match literal.get("whole_query").and_then(Value::as_bool) {
            Some(whole) => whole,
            None => literal
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.trim().eq_ignore_ascii_case(query.trim())),
        }
    })
}

/// Whether a query asks by meaning: a sentence, or four or more plain words
/// that do not ask by their form. Such words are a concept described in
/// words or a message copied from a screen; the two have the same form.
/// What a query is, is decided in one place: `search_query_kind`.
fn asks_by_meaning(query: &str) -> bool {
    match classify_query(query) {
        QueryKind::Sentence => true,
        QueryKind::ProsePhrase => crate::domains::search_query_kind::word_count(query) >= 4,
        _ => false,
    }
}

/// Whether the answer keeps the API's order of rows. A query that asks by
/// meaning and was answered by hybrid is ranked by the API with everything
/// it knows about the question. Sorting the rows again here by which of the
/// query's words each one holds moved the right row by several places, and
/// would undo any ranking the API improves. One thing is added to the API's
/// order: when the server's literal check found the whole query in the
/// code, the rows it labels exact lead ([`lead_with_exact_rows`]). Symbols,
/// quoted text, phrases with code in them and the text modes keep the
/// passes below, which exist for them. Semantic answers are not re-sorted
/// by those passes in the first place.
fn keeps_api_order(executed_mode: SearchMode, query: &str) -> bool {
    executed_mode == SearchMode::Hybrid && asks_by_meaning(query)
}

/// Put the rows the server labels as holding the query exactly before the
/// others, each group in the API's order. Returns whether a row moved.
fn lead_with_exact_rows(response: &mut SearchResponse) -> bool {
    let exact = |item: &mcp_types::api::SearchResult| {
        item.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("literal_match"))
            .and_then(Value::as_str)
            == Some("exact")
    };
    let labels: Vec<bool> = response.results.iter().map(exact).collect();
    let leading = labels.iter().take_while(|label| **label).count();
    if labels.iter().skip(leading).all(|label| !*label) {
        return false;
    }
    // A stable sort: `false` (labelled exact) sorts before `true`.
    response.results.sort_by_key(|item| !exact(item));
    true
}

fn supports_token_fusion(mode: SearchMode) -> bool {
    matches!(
        mode,
        SearchMode::Keyword | SearchMode::Hybrid | SearchMode::Refactor | SearchMode::Exhaustive
    )
}

fn apply_post_rank_fusion(response: &mut SearchResponse, query: &str) -> Option<String> {
    // Compact path rows have no content evidence or calibrated scores. Keep
    // their server order instead of manufacturing a new one from partial path
    // token overlap. Evidence-bearing local rows may still outrank stale
    // server paths.
    if !has_client_rerank_evidence(response) || response.results.len() < 2 {
        return None;
    }
    let compact_paths = is_compact_paths_response(response);

    let tokens = local_snippet_query_tokens(query);
    if tokens.is_empty() {
        return None;
    }
    let normalized_query = normalized_symbol_retry_query(query).to_lowercase();

    let mut rows: Vec<(usize, f64, f64, mcp_types::api::SearchResult)> = response
        .results
        .drain(..)
        .enumerate()
        .map(|(idx, item)| {
            let row_has_evidence = !compact_paths || result_has_rerank_evidence(&item);
            let base_score = if row_has_evidence {
                item.score.unwrap_or(0.0)
            } else {
                0.0
            };
            let content = item
                .content
                .as_deref()
                .filter(|content| !content.trim().is_empty())
                .or(item.snippet.as_deref())
                .unwrap_or_default()
                .to_lowercase();
            let path = item.file_path.as_deref().unwrap_or_default().to_lowercase();
            let location = item.location.as_deref().unwrap_or_default().to_lowercase();
            let haystack = format!("{} {} {}", content, path, location);

            let token_hits = if row_has_evidence {
                tokens
                    .iter()
                    .filter(|token| haystack.contains(token.as_str()))
                    .count()
            } else {
                0
            };
            let token_boost = (token_hits.min(3) as f64) * 0.08;
            let exact_boost = if row_has_evidence
                && normalized_query.len() >= 3
                && haystack.contains(&normalized_query)
            {
                0.16
            } else {
                0.0
            };
            let path_boost =
                if row_has_evidence && tokens.iter().any(|token| path.contains(token.as_str())) {
                    0.06
                } else {
                    0.0
                };
            let fusion_score = base_score + token_boost + exact_boost + path_boost;
            (idx, fusion_score, base_score, item)
        })
        .collect();

    rows.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.0.cmp(&b.0))
    });

    let reordered = rows
        .iter()
        .enumerate()
        .any(|(new_idx, (old_idx, _, _, _))| *old_idx != new_idx);
    response.results = rows
        .into_iter()
        .map(|(_, _, _, item)| item)
        .collect::<Vec<_>>();

    if !reordered {
        return None;
    }

    Some(
        "Applied token-aware post-rank fusion to prioritize exact path/content matches."
            .to_string(),
    )
}

/// Demote keyword search results that do not actually contain any query token
/// in their content or file path. Returns the count of demoted results.
/// Results are heavily demoted (0.1x score, sorted to bottom) rather than removed,
/// so the caller can still see them if no better results exist.
fn demote_keyword_false_positives(response: &mut SearchResponse, query: &str) -> usize {
    // A compact paths response cannot prove a lexical false positive because
    // it intentionally omits the matching content. Its server ranking remains
    // authoritative until richer evidence is available.
    if is_compact_paths_response(response) || response.results.len() < 2 {
        return 0;
    }

    // Split on whitespace AND hyphens/underscores so compound identifiers like
    // "cs-static-page-shell" generate sub-tokens ["cs", "static", "page", "shell"]
    // in addition to the full token.
    let mut tokens: Vec<String> = Vec::new();
    for word in query.split_whitespace() {
        let lower = word.to_lowercase();
        if lower.len() >= 2 {
            tokens.push(lower.clone());
        }
        for sub in lower.split(['-', '_', '.']) {
            if sub.len() >= 2 && sub != lower {
                tokens.push(sub.to_string());
            }
        }
    }
    if tokens.is_empty() {
        return 0;
    }

    // A row is demoted by where it is put, not by rewriting its score: the
    // score stays the API's own, and is shown as such.
    let mut demoted = 0usize;
    let mut holds_no_token = vec![false; response.results.len()];
    for (index, item) in response.results.iter().enumerate() {
        // The row's text is its content, or its snippet in the formats
        // that carry no content.
        let content_lower = item
            .content
            .as_deref()
            .filter(|content| !content.trim().is_empty())
            .or(item.snippet.as_deref())
            .unwrap_or_default()
            .to_lowercase();
        let path_lower = item.file_path.as_deref().unwrap_or_default().to_lowercase();
        let location_lower = item.location.as_deref().unwrap_or_default().to_lowercase();

        let has_any_token = tokens.iter().any(|t| {
            content_lower.contains(t) || path_lower.contains(t) || location_lower.contains(t)
        });

        if !has_any_token {
            holds_no_token[index] = true;
            demoted += 1;
        }
    }

    if demoted > 0 {
        // The order a tenth of the score used to give: a demoted row sorts
        // by a tenth of its score, every other row by its score.
        let mut keyed: Vec<(f64, mcp_types::api::SearchResult)> = response
            .results
            .drain(..)
            .zip(holds_no_token)
            .map(|(item, demoted)| {
                let score = item.score.unwrap_or(0.0);
                (if demoted { score * 0.1 } else { score }, item)
            })
            .collect();
        keyed.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        response.results = keyed.into_iter().map(|(_, item)| item).collect();
    }

    demoted
}

/// Maximum files returned by local glob enrichment.
const LOCAL_GLOB_MAX_RESULTS: usize = 200;
/// Maximum matched results returned by local keyword enrichment.
const LOCAL_KEYWORD_MAX_RESULTS: usize = 30;
/// Maximum file size (bytes) to read during local keyword enrichment.
const LOCAL_KEYWORD_MAX_FILE_SIZE: u64 = 1_048_576; // 1 MB
/// Timeout for local filesystem enrichment.
const LOCAL_ENRICH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

fn is_local_keyword_enrichment_query(query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Bound local fallback scans to concise query shapes.
    // Longer natural-language prompts are expensive and noisy for substring scans.
    trimmed.len() <= 160 && trimmed.split_whitespace().count() <= 10
}

fn should_apply_local_enrichment(
    executed_mode: SearchMode,
    query: &str,
    no_hits: bool,
    should_recover_compact_rows: bool,
    scope_invalid: bool,
    scope_fallback_applied: bool,
) -> bool {
    if scope_invalid {
        return false;
    }

    // When scope fallback was applied (workspace-wide retry after project miss),
    // still allow local enrichment on zero results — this is exactly when the
    // local filesystem should backstop the API.
    if scope_fallback_applied && !no_hits {
        return false;
    }

    match executed_mode {
        // Pattern: always try local enrichment on zero results, regardless of
        // whether the query contains glob characters.  For exact file paths or
        // partial path strings, `local_path_enrich` will handle the match via
        // substring comparison instead of glob matching.
        SearchMode::Pattern => no_hits,
        // Exhaustive: ALWAYS enrich with local ripgrep to catch files the
        // BM25 index missed (e.g., small re-export/import files). The API's
        // BM25 pool may not include every occurrence; ripgrep guarantees
        // complete coverage. Deduplication removes overlaps.
        SearchMode::Exhaustive => is_local_keyword_enrichment_query(query),
        SearchMode::Keyword => {
            (no_hits || should_recover_compact_rows) && is_local_keyword_enrichment_query(query)
        }
        // For all other modes (Hybrid, Semantic, Crawl, Refactor, Team),
        // enrich with local results when the API returned nothing and the
        // query shape is suitable for substring/ripgrep scanning.
        _ => no_hits && is_local_keyword_enrichment_query(query),
    }
}

/// Enrich pattern/glob search results with local filesystem matches.
/// Uses the `ignore` crate to respect .gitignore and walk efficiently.
fn local_glob_enrich(
    folder_path: &Path,
    pattern: &str,
    existing_paths: &HashSet<String>,
) -> Vec<mcp_types::api::SearchResult> {
    use globset::Glob;

    // Build glob matcher from the pattern.
    // Support both bare patterns like "*.toml" and qualified like "**/*.toml".
    let glob_pattern = if pattern.contains('/') || pattern.starts_with("**") {
        pattern.to_string()
    } else {
        format!("**/{}", pattern)
    };

    let glob = match Glob::new(&glob_pattern) {
        Ok(g) => g.compile_matcher(),
        Err(_) => return Vec::new(),
    };

    let walker = ignore::WalkBuilder::new(folder_path)
        .hidden(true) // skip hidden files
        .git_ignore(true) // respect .gitignore
        .git_global(true)
        .git_exclude(true)
        .build();

    let mut results = Vec::new();
    for entry in walker {
        if results.len() >= LOCAL_GLOB_MAX_RESULTS {
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        let relative = path
            .strip_prefix(folder_path)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();

        if is_artifact_like_path(&relative)
            || ContextStreamClient::ingest_ignores_relative_path(folder_path, &relative)
        {
            continue;
        }
        if !glob.is_match(&relative) && !glob.is_match(path) {
            continue;
        }
        if existing_paths.contains(&relative) {
            continue;
        }
        let lang = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_string());

        results.push(mcp_types::api::SearchResult {
            id: relative.clone(),
            file_path: Some(relative.clone()),
            location: Some(relative),
            language: lang,
            metadata: Some(serde_json::json!({"source": "local_filesystem"})),
            ..Default::default()
        });
    }

    results
}

/// Enrich pattern search results with local filesystem path-substring matches.
/// Used when the pattern query is not a glob (no `*` or `?`) — e.g. an exact
/// file path or partial path fragment. Walks the tree and checks if the query
/// appears as a case-insensitive substring of each relative path.
fn local_path_enrich(
    folder_path: &Path,
    query: &str,
    existing_paths: &HashSet<String>,
) -> Vec<mcp_types::api::SearchResult> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }

    let walker = ignore::WalkBuilder::new(folder_path)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .build();

    let mut results = Vec::new();
    for entry in walker {
        if results.len() >= LOCAL_GLOB_MAX_RESULTS {
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        let relative = path
            .strip_prefix(folder_path)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();

        if is_artifact_like_path(&relative)
            || ContextStreamClient::ingest_ignores_relative_path(folder_path, &relative)
        {
            continue;
        }
        if existing_paths.contains(&relative) {
            continue;
        }

        // Exact match or case-insensitive substring match on relative path
        if relative == query || relative.to_lowercase().contains(&needle) {
            let lang = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_string());

            let score = if relative == query { 1.0 } else { 0.8 };

            results.push(mcp_types::api::SearchResult {
                id: relative.clone(),
                file_path: Some(relative.clone()),
                location: Some(relative),
                language: lang,
                score: Some(score),
                metadata: Some(serde_json::json!({"source": "local_filesystem", "match_type": "path_substring"})),
                ..Default::default()
            });
        }
    }

    results
}

fn normalize_file_type_filter(file_types: Option<&[String]>) -> Option<HashSet<String>> {
    let mut normalized = HashSet::new();
    for file_type in file_types.unwrap_or(&[]) {
        let trimmed = file_type.trim().trim_start_matches('.');
        if !trimmed.is_empty() {
            normalized.insert(trimmed.to_lowercase());
        }
    }
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn path_matches_file_type_filter(path: &Path, filter: &HashSet<String>) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    filter.contains(&ext.to_lowercase())
}

fn extract_local_match_snippet(
    content: &str,
    match_line_index: usize,
    context_lines: usize,
    max_chars: usize,
) -> String {
    let lines: Vec<&str> = content.lines().collect();
    // A line past the end of the file (the file is shorter on disk than when
    // it was indexed) has no local snippet; slicing past it panicked and a
    // release build aborted the server (#443).
    if match_line_index >= lines.len() {
        return String::new();
    }

    let start = match_line_index.saturating_sub(context_lines);
    let end = (match_line_index + context_lines + 1).min(lines.len());
    let mut snippet = lines[start..end].join("\n");
    if snippet.chars().count() > max_chars {
        snippet = snippet.chars().take(max_chars).collect();
        snippet.push_str("...");
    }
    snippet
}

/// Where a result's file is in the checkout at `folder_path`, or `None` when it
/// is not a file of that checkout: a path with `..` in it, an absolute path
/// elsewhere, or one that a symlink takes out of the folder.
fn local_result_path(folder_path: &Path, file_path: &str) -> Option<PathBuf> {
    let normalized = strip_trailing_line_suffix(&file_path.replace('\\', "/"));
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }

    let candidate = Path::new(trimmed);
    if candidate
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }

    let path = if candidate.is_absolute() {
        candidate
            .starts_with(folder_path)
            .then(|| candidate.to_path_buf())?
    } else {
        folder_path.join(candidate)
    };
    resolves_inside(&path, folder_path).then_some(path)
}

/// Whether `path` is inside `root` once symlinks are followed, on both sides:
/// the root is often reached through a symlink itself. A path that is not on
/// disk, such as a deleted file, is judged by its nearest folder that is.
fn resolves_inside(path: &Path, root: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let Ok(root) = root.canonicalize() else {
        // No folder, so no file in it to read either.
        return !path.exists();
    };
    for place in path.ancestors() {
        match place.canonicalize() {
            Ok(real) => return real.starts_with(&root),
            Err(error) if matches!(error.kind(), NotFound | NotADirectory) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Whether `path` is a symlink to a file that ingest leaves out, by its rules
/// or because its name is one that holds credentials. The link's own name does
/// not say so.
fn links_to_withheld_file(folder_path: &Path, path: &Path) -> bool {
    let (Ok(root), Ok(real)) = (folder_path.canonicalize(), path.canonicalize()) else {
        return false;
    };
    let Ok(real) = real.strip_prefix(&root) else {
        return true;
    };
    if path.strip_prefix(folder_path) == Ok(real) {
        return false;
    }
    real.file_name()
        .is_some_and(|name| ContextStreamClient::is_secret_file_name(&name.to_string_lossy()))
        || ContextStreamClient::ingest_ignores_relative_path(folder_path, &real.to_string_lossy())
}

fn local_snippet_query_tokens(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    if let Some(literal) = extract_quoted_literal(query) {
        let literal = literal.trim().to_ascii_lowercase();
        if literal.len() >= 2 {
            tokens.push(literal);
        }
    }

    let normalized = normalized_symbol_retry_query(query);
    for word in normalized.split_whitespace() {
        let lower = word
            .trim_matches(|c: char| c == '"' || c == '\'' || c == '`')
            .to_ascii_lowercase();
        if lower.len() >= 2 {
            tokens.push(lower.clone());
        }
        for sub in lower.split(['-', '_', '/']) {
            if sub.len() >= 2 && sub != lower {
                tokens.push(sub.to_string());
            }
        }
    }

    tokens.sort();
    tokens.dedup();
    tokens
}

fn local_match_line_index(
    content: &str,
    query: &str,
    fallback_start_line: Option<i64>,
) -> Option<usize> {
    let tokens = local_snippet_query_tokens(query);
    if !tokens.is_empty() {
        // Preserve an already matching location, including later occurrences
        // in the same file. Only relocate a stale/non-matching chunk anchor.
        if let Some(index) = fallback_start_line
            .filter(|line| *line > 0)
            .map(|line| (line - 1) as usize)
        {
            if content.lines().nth(index).is_some_and(|line| {
                let lower = line.to_ascii_lowercase();
                tokens.iter().any(|token| lower.contains(token))
            }) {
                return Some(index);
            }
        }
        for (idx, line) in content.lines().enumerate() {
            let line_lower = line.to_ascii_lowercase();
            if tokens.iter().any(|token| line_lower.contains(token)) {
                return Some(idx);
            }
        }
    }

    // The indexed line only where the local file still has it (#443): a
    // shorter file keeps the indexed snippet instead.
    match fallback_start_line {
        Some(line) if line > 0 => {
            let index = (line - 1) as usize;
            (index < content.lines().count()).then_some(index)
        }
        _ => Some(0),
    }
}

fn mark_local_overlay(item: &mut mcp_types::api::SearchResult) {
    item.origin = Some("local_overlay_filesystem".to_string());

    let mut metadata = item
        .metadata
        .take()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    metadata.insert(
        "snippet_source".to_string(),
        serde_json::json!("local_overlay_filesystem"),
    );
    metadata.insert(
        "source".to_string(),
        serde_json::json!("local_working_tree"),
    );
    item.metadata = Some(serde_json::Value::Object(metadata));
}

/// Drop indexed results whose backing file no longer exists in the local
/// working tree or are excluded by its current ingest rules. Only files that
/// resolve under `folder_path` are considered:
/// memory results and paths outside the local tree (or that
/// can't be resolved locally, e.g. remote/hosted searches) are always kept so
/// this never prunes legitimately-remote hits. Returns the number removed and
/// refreshes `response.total`/`paths` to match.
fn prune_deleted_file_results(response: &mut SearchResponse, folder_path: &Path) -> usize {
    let before = response.results.len();
    let mut removed_paths: HashSet<String> = HashSet::new();

    response.results.retain(|item| {
        if is_memory_result(item) {
            return true;
        }
        let Some(file_path) = item.file_path.as_deref() else {
            return true;
        };
        // Only prune when the path resolves under the local folder; otherwise
        // we can't make a trustworthy existence judgement (keep it).
        let Some(local_path) = local_result_path(folder_path, file_path) else {
            return true;
        };
        let relative = local_path.strip_prefix(folder_path).unwrap_or(&local_path);
        if !ContextStreamClient::ingest_ignores_relative_path(
            folder_path,
            &relative.to_string_lossy(),
        ) && (local_path.exists() || is_artifact_like_path(&relative.to_string_lossy()))
        {
            return true;
        }
        removed_paths.insert(file_path.to_string());
        false
    });

    let removed = before.saturating_sub(response.results.len());
    if removed > 0 {
        response.total = Some(response.results.len() as i64);
        response.count = response.total;
        if !response.paths.is_empty() {
            response
                .paths
                .retain(|p| !removed_paths.contains(p.as_str()));
        }
    }
    removed
}

/// Refresh the rows of an answer from the local checkout.
///
/// Ranked rows are pointers into a file: a row whose
/// indexed line no longer holds a query word is moved to the first line that
/// does, and rows of deleted files are dropped. That is safe there because a
/// ranked row claims only "look here", its text is a preview of the chunk
/// around the place, and the caller reads the file before acting on it.
///
/// Exhaustive and refactor rows are the index's answer and are never
/// refreshed (see `settle_line_rows`).
fn refresh_indexed_result_snippets_from_local_files(
    response: &mut SearchResponse,
    folder_path: &Path,
    query: &str,
    context_lines: usize,
    content_max_chars: usize,
) -> usize {
    if !folder_path.is_dir() {
        return 0;
    }
    // Remove old indexed content too, rather than merely skipping the disk
    // read and leaving a previously uploaded excluded snippet in the response.
    prune_deleted_file_results(response, folder_path);
    let mut refreshed = 0usize;

    for item in response.results.iter_mut() {
        if is_memory_result(item) {
            continue;
        }

        let Some(file_path) = item.file_path.as_deref() else {
            continue;
        };
        let Some(local_path) = local_result_path(folder_path, file_path) else {
            continue;
        };
        // Only the part inside the checkout says whether it is build output.
        let relative = local_path.strip_prefix(folder_path).unwrap_or(&local_path);
        if is_artifact_like_path(&relative.to_string_lossy()) {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(&local_path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > LOCAL_KEYWORD_MAX_FILE_SIZE {
            continue;
        }
        if links_to_withheld_file(folder_path, &local_path) {
            continue;
        }

        let Ok(content) = std::fs::read_to_string(&local_path) else {
            continue;
        };
        let Some(match_line_index) = local_match_line_index(&content, query, item.start_line)
        else {
            continue;
        };

        let snippet = extract_local_match_snippet(
            &content,
            match_line_index,
            context_lines,
            content_max_chars.max(50),
        );
        if snippet.is_empty() {
            continue;
        }

        if item.content.as_deref() != Some(snippet.as_str()) {
            item.content = Some(snippet);
            refreshed += 1;
        }
        let line = (match_line_index + 1) as i64;
        item.start_line = Some(line);
        item.location = Some(format!("{file_path}:{line}"));
        mark_local_overlay(item);
    }

    refreshed
}

/// Refreshing a stale anchor or merging a local hit can make two rows refer
/// to the same line. Compare paths under the actual checkout root so an
/// absolute API path and a relative local path do not survive as twins.
fn deduplicate_local_result_locations(response: &mut SearchResponse, folder_path: &Path) {
    let mut seen = HashSet::new();
    let before = response.results.len();
    response.results.retain(|item| {
        if is_memory_result(item) {
            return true;
        }
        // A row without a line cannot be told from another row of the same
        // file, so only a located row can be a twin.
        let Some(line) = item.start_line else {
            return true;
        };
        let Some(path) = item
            .file_path
            .as_deref()
            .and_then(|path| local_result_path(folder_path, path))
        else {
            return true;
        };
        seen.insert((path, line))
    });
    let removed = before - response.results.len();
    if removed > 0 {
        response.total = Some(
            (response.total.unwrap_or(before as i64) - removed as i64)
                .max(response.results.len() as i64),
        );
    }
}

/// Enrich keyword/exhaustive search results by invoking ripgrep on the local tree.
/// Falls back to the naive walker-based scan if `rg` is not available.
#[cfg(test)]
fn local_keyword_enrich(
    folder_path: &Path,
    query: &str,
    existing_paths: &HashSet<String>,
    file_type_filter: Option<&HashSet<String>>,
    context_lines: usize,
    content_max_chars: usize,
    include_existing_path_matches: bool,
) -> Vec<mcp_types::api::SearchResult> {
    local_keyword_enrich_checked(
        folder_path,
        query,
        existing_paths,
        file_type_filter,
        context_lines,
        content_max_chars,
        include_existing_path_matches,
    )
    .results
}

fn local_keyword_enrich_checked(
    folder_path: &Path,
    query: &str,
    existing_paths: &HashSet<String>,
    file_type_filter: Option<&HashSet<String>>,
    context_lines: usize,
    content_max_chars: usize,
    include_existing_path_matches: bool,
) -> LocalEnrichOutcome {
    let normalized_query = normalized_symbol_retry_query(query);
    if normalized_query.is_empty() {
        return LocalEnrichOutcome::default();
    }

    if let Some(diagnostic) = local_enrichment_root_diagnostic(folder_path) {
        return LocalEnrichOutcome::diagnostic(diagnostic);
    }

    match local_keyword_enrich_rg_checked(
        folder_path,
        &normalized_query,
        existing_paths,
        file_type_filter,
        context_lines,
        content_max_chars,
        include_existing_path_matches,
    ) {
        Some(results) => results,
        None => LocalEnrichOutcome::from_results(local_keyword_enrich_fallback(
            folder_path,
            &normalized_query,
            existing_paths,
            file_type_filter,
            context_lines,
            content_max_chars,
            include_existing_path_matches,
        )),
    }
}

fn local_enrichment_root_diagnostic(folder_path: &Path) -> Option<LocalEnrichDiagnostic> {
    let metadata = match std::fs::metadata(folder_path) {
        Ok(metadata) => metadata,
        Err(err) => {
            return Some(LocalEnrichDiagnostic::from_io_error(
                folder_path,
                "metadata",
                err,
            ));
        }
    };

    if !metadata.is_dir() {
        return Some(LocalEnrichDiagnostic::new(
            "invalid_root",
            folder_path,
            "local search root is not a directory",
        ));
    }

    if let Err(err) = std::fs::read_dir(folder_path) {
        return Some(LocalEnrichDiagnostic::from_io_error(
            folder_path,
            "read_dir",
            err,
        ));
    }

    None
}

/// Primary ripgrep-backed local search. Returns `None` if rg is not found.
fn local_keyword_enrich_rg_checked(
    folder_path: &Path,
    query: &str,
    existing_paths: &HashSet<String>,
    file_type_filter: Option<&HashSet<String>>,
    context_lines: usize,
    content_max_chars: usize,
    include_existing_path_matches: bool,
) -> Option<LocalEnrichOutcome> {
    let rg_path = which_rg()?;
    let mut cmd = Command::new(rg_path);
    cmd.arg("--json")
        .arg("--max-count")
        .arg("3")
        .arg("--max-filesize")
        .arg("1M")
        .arg("-i")
        .arg("--no-heading");

    if context_lines > 0 {
        cmd.arg("-C").arg(context_lines.min(6).to_string());
    }

    if let Some(filter) = file_type_filter {
        for ext in filter {
            cmd.arg("--glob").arg(format!("*.{}", ext));
        }
    }

    cmd.arg("--").arg(query).arg(folder_path);

    let output = match cmd.output() {
        Ok(output) => output,
        Err(err) => {
            return Some(LocalEnrichOutcome::diagnostic(
                LocalEnrichDiagnostic::from_io_error(folder_path, "ripgrep", err),
            ));
        }
    };
    if !output.status.success() && output.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if output.status.code() == Some(1) && stderr.is_empty() {
            return Some(LocalEnrichOutcome::default());
        }

        let detail = if stderr.is_empty() {
            format!("ripgrep exited with status {} and no stdout", output.status)
        } else {
            format!("ripgrep exited with status {}: {}", output.status, stderr)
        };
        let kind = if stderr.to_ascii_lowercase().contains("permission denied") {
            "permission_denied"
        } else {
            "ripgrep_failed"
        };
        return Some(LocalEnrichOutcome::diagnostic(LocalEnrichDiagnostic::new(
            kind,
            folder_path,
            detail,
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut results: Vec<mcp_types::api::SearchResult> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();

    for line in stdout.lines() {
        if results.len() >= LOCAL_KEYWORD_MAX_RESULTS {
            break;
        }
        let parsed: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if parsed.get("type").and_then(|v| v.as_str()) != Some("match") {
            continue;
        }
        let data = match parsed.get("data") {
            Some(d) => d,
            None => continue,
        };

        let abs_path_str = data
            .get("path")
            .and_then(|p| p.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("");
        let abs_path = Path::new(abs_path_str);
        let relative = abs_path
            .strip_prefix(folder_path)
            .unwrap_or(abs_path)
            .to_string_lossy()
            .to_string();

        if is_artifact_like_path(&relative) {
            continue;
        }
        if existing_paths.contains(&relative) && !include_existing_path_matches {
            continue;
        }
        if !seen_paths.insert(relative.clone()) {
            continue;
        }
        // Apply the ingest ignore rules (`.contextignore`,
        // `.contextstream/ignore`, `.p4ignore`, Plastic, Unity), which
        // ripgrep does not know about, so excluded content never reaches
        // the agent through this disk scan.
        if ContextStreamClient::ingest_ignores_relative_path(folder_path, &relative) {
            continue;
        }

        let line_number = data.get("line_number").and_then(|n| n.as_i64());
        let match_text = data
            .get("lines")
            .and_then(|l| l.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("");

        let snippet = if !match_text.is_empty() {
            let truncated: String = match_text.chars().take(content_max_chars.max(50)).collect();
            Some(truncated)
        } else {
            None
        };

        let lang = abs_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_string());

        results.push(mcp_types::api::SearchResult {
            id: relative.clone(),
            content: snippet,
            score: Some(1.0),
            file_path: Some(relative.clone()),
            location: Some(relative),
            start_line: line_number,
            language: lang,
            metadata: Some(
                serde_json::json!({"source": "local_ripgrep", "match": "content", "snippet_source": "rg"}),
            ),
            ..Default::default()
        });
    }

    let diagnostic = if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        (!stderr.is_empty()).then(|| {
            let kind = if stderr.to_ascii_lowercase().contains("permission denied") {
                "permission_denied"
            } else {
                "ripgrep_partial_failure"
            };
            LocalEnrichDiagnostic::new(
                kind,
                folder_path,
                format!(
                    "ripgrep returned partial results with status {}: {}",
                    output.status, stderr
                ),
            )
        })
    } else {
        None
    };

    Some(LocalEnrichOutcome {
        results,
        diagnostic,
    })
}

fn which_rg() -> Option<std::path::PathBuf> {
    static RG_PATH: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    RG_PATH
        .get_or_init(|| {
            for candidate in &["rg", "/usr/bin/rg", "/usr/local/bin/rg"] {
                if std::process::Command::new(candidate)
                    .arg("--version")
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
                {
                    return Some(std::path::PathBuf::from(candidate));
                }
            }
            None
        })
        .clone()
}

/// Fallback walker-based scan when ripgrep is not available.
fn local_keyword_enrich_fallback(
    folder_path: &Path,
    query: &str,
    existing_paths: &HashSet<String>,
    file_type_filter: Option<&HashSet<String>>,
    context_lines: usize,
    content_max_chars: usize,
    include_existing_path_matches: bool,
) -> Vec<mcp_types::api::SearchResult> {
    let query_lower = query.to_lowercase();
    let walker = ignore::WalkBuilder::new(folder_path)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .build();

    let mut results = Vec::new();
    for entry in walker {
        if results.len() >= LOCAL_KEYWORD_MAX_RESULTS {
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if meta.len() > LOCAL_KEYWORD_MAX_FILE_SIZE {
                continue;
            }
        }
        let path = entry.path();
        let relative = path
            .strip_prefix(folder_path)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string();

        if is_artifact_like_path(&relative) {
            continue;
        }
        if existing_paths.contains(&relative) && !include_existing_path_matches {
            continue;
        }
        if let Some(filter) = file_type_filter {
            if !path_matches_file_type_filter(path, filter) {
                continue;
            }
        }
        if ContextStreamClient::ingest_ignores_relative_path(folder_path, &relative) {
            continue;
        }

        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name.to_lowercase().contains(&query_lower) {
            let lang = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_string());
            results.push(mcp_types::api::SearchResult {
                id: relative.clone(),
                score: Some(1.0),
                file_path: Some(relative.clone()),
                location: Some(relative),
                language: lang,
                metadata: Some(
                    serde_json::json!({"source": "local_filesystem", "match": "filename"}),
                ),
                ..Default::default()
            });
            continue;
        }

        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        if content.to_lowercase().contains(&query_lower) {
            let match_line_index = content
                .lines()
                .enumerate()
                .find(|(_, line)| line.to_lowercase().contains(&query_lower))
                .map(|(i, _)| i);
            let start_line = match_line_index.map(|line| (line + 1) as i64);
            let snippet = match_line_index
                .map(|line| {
                    extract_local_match_snippet(
                        &content,
                        line,
                        context_lines,
                        content_max_chars.max(50),
                    )
                })
                .filter(|value| !value.is_empty());

            let lang = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_string());
            results.push(mcp_types::api::SearchResult {
                id: relative.clone(),
                content: snippet,
                score: Some(1.0),
                file_path: Some(relative.clone()),
                location: Some(relative),
                start_line,
                language: lang,
                metadata: Some(
                    serde_json::json!({"source": "local_filesystem", "match": "content", "snippet_source": "local"}),
                ),
                ..Default::default()
            });
        }
    }

    results
}

/// Most related projects searched per call, results kept per project, and
/// the bound on each related search.
const MAX_RELATED_SEARCH_PROJECTS: usize = 3;
const RELATED_RESULTS_PER_PROJECT: usize = 5;
const RELATED_SEARCH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2_500);
/// How long a search answer waits, once its primary result is ready, for
/// related-project searches still running. They start beside the primary
/// search, so most have finished by then. Before, the pass started after the
/// primary result and the answer waited up to RELATED_SEARCH_TIMEOUT for the
/// slowest related project, so one slow related project held the whole answer.
const RELATED_GRACE_AFTER_PRIMARY: std::time::Duration = std::time::Duration::from_millis(250);

/// How long a callers question waits for the code graph's answer (its
/// status read and its usages request together) before the ordinary search
/// answers it. It waits this long only for an answer that may still come:
/// a status that is not current, and a request that fails, end the wait at
/// once.
const STRUCTURE_WAIT: std::time::Duration = std::time::Duration::from_millis(800);

/// Whether this checkout has the file and does not ignore it. A path that
/// does not resolve under the folder is not one it has.
fn local_path_visible(folder_path: &Path, file_path: &str) -> bool {
    local_result_path(folder_path, file_path).is_some_and(|local_path| {
        let relative = local_path.strip_prefix(folder_path).unwrap_or(&local_path);
        local_path.exists()
            && !ContextStreamClient::ingest_ignores_relative_path(
                folder_path,
                &relative.to_string_lossy(),
            )
    })
}

/// Whether every path is in the checkout rooted at `folder`, when there
/// is one: the code graph feature shows a path only when the checkout
/// shows it. The graph's paths are relative to the folder the project is
/// indexed from, so `folder` is that root ([`indexed_checkout_root`]),
/// never a folder inside it.
fn all_in_checkout<'a>(folder: Option<&Path>, mut paths: impl Iterator<Item = &'a str>) -> bool {
    folder.is_none_or(|folder| paths.all(|path| local_path_visible(folder, path)))
}

/// Whether the folder holds a ContextStream config, in whatever state: the
/// nearest one above a folder decides what the folder belongs to. A
/// `.contextstream` directory with no config in it (ignore rules only) is
/// none.
fn holds_checkout_config(folder: &Path) -> bool {
    let is_there = |path: &Path| {
        path.symlink_metadata().map_or_else(
            |error| error.kind() != std::io::ErrorKind::NotFound,
            |_| true,
        )
    };
    let config_dir = folder.join(".contextstream");
    match config_dir.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => is_there(&config_dir.join("config.json")),
        _ => is_there(&config_dir),
    }
}

/// Whether the folder holds `.git` in whatever form: a repository's
/// directory, or the file a git worktree or a submodule has.
fn holds_git_entry(folder: &Path) -> bool {
    folder.join(".git").symlink_metadata().map_or_else(
        |error| error.kind() != std::io::ErrorKind::NotFound,
        |_| true,
    )
}

/// The folder the session's project is indexed from, for a session opened
/// in `session_folder`: the nearest folder at or above it that holds a
/// ContextStream config, when that config binds exactly that folder to the
/// project (the binding that linking the folder, or indexing it from this
/// machine, writes). The code graph's paths are relative to it. The walk
/// stops at the session's own repository, the first folder that holds
/// `.git`: its files are the ones the graph's paths must resolve in, and a
/// config above it binds another checkout. `None` when the nearest config
/// binds another folder, project or workspace, when the session's
/// repository is not bound itself, or when there is no config up to the
/// home directory: the indexed root is not known, and a path of the graph
/// cannot be checked against this checkout.
fn indexed_checkout_root(
    session_folder: &Path,
    workspace_id: Option<Uuid>,
    project_id: Uuid,
) -> Option<PathBuf> {
    let opened = std::fs::canonicalize(session_folder).ok()?;
    let home = dirs::home_dir();
    for folder in opened.ancestors() {
        if holds_checkout_config(folder) {
            return mcp_session::auto_init::checkout_binding_matches(
                &folder.to_string_lossy(),
                workspace_id,
                project_id,
            )
            .then(|| folder.to_path_buf());
        }
        if holds_git_entry(folder) || home.as_deref() == Some(folder) {
            break;
        }
    }
    None
}

/// The project a graph answer may be given for: the session's own (`own`,
/// when the scope step neither replaced nor corrected it), when the request
/// named no project or named that one (`asked`, as the scope step read
/// it: by id or by name), the search goes to it first, and the session's
/// checkout, where its project is known, is that project's.
fn graph_answer_project(
    own: Option<Uuid>,
    asked: Option<Uuid>,
    searched_first: Option<Uuid>,
    of_checkout: [Option<Uuid>; 2],
) -> Option<Uuid> {
    own.filter(|own| {
        asked.is_none_or(|asked| asked == *own)
            && searched_first == Some(*own)
            && of_checkout.iter().flatten().all(|project| project == own)
    })
}

/// Why [`graph_answer_project`] gave no project for a session whose scope
/// was neither replaced nor corrected: the session has no project of its
/// own, the request named another, the search goes to another first, or
/// the session's checkout is another project's.
fn graph_project_miss(
    own: Option<Uuid>,
    asked: Option<Uuid>,
    searched_first: Option<Uuid>,
) -> crate::domains::search_structure::GraphFallback {
    use crate::domains::search_structure::GraphFallback;
    match own {
        None => GraphFallback::NoSessionProject,
        Some(own) if asked.is_some_and(|asked| asked != own) => GraphFallback::OtherProject,
        Some(own) if searched_first != Some(own) => GraphFallback::SearchedElsewhere,
        Some(_) => GraphFallback::CheckoutProject,
    }
}

/// A graph answer that fits the answer's size limit whole: at most `limit`
/// rows (callers, or functions a change reaches), as many as fit with every
/// field, and as many of the matched definitions as leave room for one. The
/// size cut is asked before the answer is built, so it finds nothing to cut
/// afterwards and the continuation is the row after the last row shown.
/// `None` when not even one row fits.
fn fit_graph_answer(
    page: &dyn crate::domains::search_structure::GraphPage,
    limit: usize,
    minimal: bool,
) -> Option<(String, Value)> {
    let fits = |shown: usize, listed: usize| {
        let (text, structured) = page.render(shown, listed, minimal);
        let (kept_text, kept) = budget_search_tool_payload(text.clone(), structured.clone());
        (kept_text == text && kept == structured).then_some((text, structured))
    };
    let most = page.rows_left().min(limit.max(1));
    let mut listed = page
        .matched_count()
        .min(crate::domains::search_structure::MATCHED_LISTED_MAX);
    loop {
        if let Some(mut best) = fits(1, listed) {
            // The most rows that fit: fewer rows are never larger.
            let (mut low, mut high) = (1, most);
            while low < high {
                let middle = low + (high - low).div_ceil(2);
                match fits(middle, listed) {
                    Some(answer) => {
                        best = answer;
                        low = middle;
                    }
                    None => high = middle - 1,
                }
            }
            return Some(best);
        }
        if listed == 0 {
            return None;
        }
        listed /= 2;
    }
}

struct RelatedProjectHits {
    project: crate::domains::working_set::RelatedProject,
    total: usize,
    hits: Vec<mcp_types::api::SearchResult>,
    /// The mode that answered this project's search: its rows are checked
    /// in that mode, not the primary search's.
    executed_mode: SearchMode,
    /// Why this project's search answered in another mode or from a
    /// fallback, when it did.
    fallback: Option<String>,
}

/// One labelled search of one related project. Failures, timeouts, invalid
/// scopes and empty results are `None`. `keyword_name`: the name a routed
/// callers question asks about, which its keyword search looks for, as the
/// primary search's does.
async fn search_one_related_project(
    client: ContextStreamClient,
    requested_mode: SearchMode,
    base_params: SearchParams,
    query: String,
    keyword_name: Option<String>,
    project: crate::domains::working_set::RelatedProject,
) -> RelatedSearchOutcome {
    let mut params = base_params;
    params.project_id = Some(project.id);
    params.limit = Some(RELATED_RESULTS_PER_PROJECT as i64);
    params.offset = None;
    params.cursor = None;
    // The checkout overlay and editor hints belong to the primary
    // project's checkout.
    params.installation_id = None;
    params.checkout_locator = None;
    params.hot_paths_hint = None;
    // Only the related project's own results are shown; the code of linked
    // workspaces it would also search is discarded, so it is not searched.
    params.linked = Some(false);
    let outcome = tokio::time::timeout(
        RELATED_SEARCH_TIMEOUT,
        run_search_for_mode(
            &client,
            requested_mode,
            params,
            &query,
            keyword_name.as_deref(),
            false,
        ),
    )
    .await;
    match outcome {
        Ok(Ok((response, executed_mode, mode_note))) if response.scope_is_valid() => {
            // A count beside a zero total is still a count.
            let total = response
                .total
                .unwrap_or(0)
                .max(response.count.unwrap_or(0))
                .max(0) as usize;
            let total = total.max(response.results.len()).max(response.paths.len());
            // Which name a routed callers question's keyword search looked
            // for is the primary answer's to say, once, above its rows: as
            // this project's fallback it would read as one of its own, and
            // the answer would leave its own out as already said.
            let mode_note = match keyword_name.as_deref().map(callers_name_note) {
                Some(name_note) => mode_note.and_then(|note| {
                    let rest = note.replacen(name_note.as_str(), "", 1);
                    let rest = rest.trim();
                    (!rest.is_empty()).then(|| rest.to_string())
                }),
                None => mode_note,
            };
            let fallback = mode_note.or_else(|| {
                (response.fallback_used == Some(true)).then(|| {
                    response
                        .fallback_reason
                        .clone()
                        .unwrap_or_else(|| "the server used a fallback".to_string())
                })
            });
            // A count or paths answer holds matches without rows: it is
            // still an answer with matches.
            if total == 0 {
                return RelatedSearchOutcome::Answered(None);
            }
            RelatedSearchOutcome::Answered(Some(RelatedProjectHits {
                project,
                total,
                executed_mode,
                fallback,
                hits: response
                    .results
                    .into_iter()
                    .take(RELATED_RESULTS_PER_PROJECT)
                    .collect(),
            }))
        }
        Ok(_) => RelatedSearchOutcome::Failed,
        Err(_) => RelatedSearchOutcome::TimedOut,
    }
}

/// How one related-project search ended.
enum RelatedSearchOutcome {
    /// It answered: with hits to show, or with none.
    Answered(Option<RelatedProjectHits>),
    /// It failed, or its scope was refused.
    Failed,
    /// It ran past RELATED_SEARCH_TIMEOUT.
    TimedOut,
}

/// What the background task of a related pass reports.
enum RelatedReport {
    /// How many searches it started.
    Started(usize),
    /// One search ended: its place in the working set, how, and after how
    /// long.
    Ended {
        order: usize,
        outcome: RelatedSearchOutcome,
        elapsed: Duration,
    },
}

/// How a related pass's searches ended, for the call's stages.
#[derive(Default)]
struct RelatedTally {
    started: Option<usize>,
    finished: RelatedOutcomeCount,
    failed: RelatedOutcomeCount,
    cut_off: RelatedOutcomeCount,
}

#[derive(Default)]
struct RelatedOutcomeCount {
    count: usize,
    ms_max: u64,
}

impl RelatedOutcomeCount {
    fn add(&mut self, elapsed: Duration) {
        self.count += 1;
        self.ms_max = self
            .ms_max
            .max(elapsed.as_millis().min(u128::from(u64::MAX)) as u64);
    }
}

impl RelatedTally {
    fn record(&self) {
        record_stage(
            "related_started",
            Value::from(self.started.unwrap_or(0) as u64),
        );
        for (name, outcome) in [
            ("related_finished", &self.finished),
            ("related_failed", &self.failed),
            ("related_cut_off", &self.cut_off),
        ] {
            record_stage(name, Value::from(outcome.count as u64));
            if outcome.count > 0 {
                record_stage(&format!("{name}_ms_max"), Value::from(outcome.ms_max));
            }
        }
    }
}

/// Aborts its task when dropped, so a search call that returns early (an
/// error, a refused key) does not leave related searches running.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The related-project searches of one search call, running in the
/// background beside the primary search. `finish_within` takes what has
/// finished by a deadline; whatever is still running then is cancelled.
struct RelatedSearchPass {
    primary: Uuid,
    started: tokio::time::Instant,
    reports: tokio::sync::mpsc::UnboundedReceiver<RelatedReport>,
    _task: AbortOnDrop,
}

impl RelatedSearchPass {
    /// One search per related project of `primary`'s working set (at most
    /// MAX_RELATED_SEARCH_PROJECTS), all in parallel, started now.
    fn start(
        client: &ContextStreamClient,
        requested_mode: SearchMode,
        base_params: &SearchParams,
        query: &str,
        keyword_name: Option<&str>,
        primary: Uuid,
    ) -> Self {
        let client = client.clone();
        let base_params = base_params.clone();
        let query = query.to_string();
        let keyword_name = keyword_name.map(str::to_string);
        Self::spawn(primary, async move {
            let related =
                crate::domains::working_set::related_projects_for(&client, primary).await?;
            Some(
                related
                    .into_iter()
                    .take(MAX_RELATED_SEARCH_PROJECTS)
                    .map(|project| {
                        futures::FutureExt::boxed(search_one_related_project(
                            client.clone(),
                            requested_mode,
                            base_params.clone(),
                            query.clone(),
                            keyword_name.clone(),
                            project,
                        ))
                    })
                    .collect(),
            )
        })
    }

    /// Run the searches `searches` resolves to (`None`: the working set
    /// could not be read) in a task of their own, reporting each finished
    /// one with its place in the working set. The task runs as the caller:
    /// on the hosted gateway the caller's credentials and cache identity
    /// live in task locals, which a bare `tokio::spawn` drops. The API
    /// requests the task makes are recorded in the call's stages under
    /// `related_` (`mcp_client::stage_timings::carry_stages`), for as long
    /// as the call runs; `finish_within` records how each related search
    /// ended.
    fn spawn<S>(primary: Uuid, searches: S) -> Self
    where
        S: std::future::Future<
                Output = Option<Vec<futures::future::BoxFuture<'static, RelatedSearchOutcome>>>,
            > + Send
            + 'static,
    {
        let (sender, reports) = tokio::sync::mpsc::unbounded_channel();
        let work = mcp_client::stage_timings::carry_stages("related", async move {
            let Some(searches) = searches.await else {
                return;
            };
            if sender.send(RelatedReport::Started(searches.len())).is_err() {
                return;
            }
            let mut pending: futures::stream::FuturesUnordered<_> = searches
                .into_iter()
                .enumerate()
                .map(|(order, search)| async move {
                    let began = tokio::time::Instant::now();
                    let outcome = search.await;
                    RelatedReport::Ended {
                        order,
                        outcome,
                        elapsed: began.elapsed(),
                    }
                })
                .collect();
            while let Some(report) = futures::StreamExt::next(&mut pending).await {
                if sender.send(report).is_err() {
                    return;
                }
            }
        });
        let task = mcp_client::spawn_with_task_context(work);
        Self {
            primary,
            started: tokio::time::Instant::now(),
            reports,
            _task: AbortOnDrop(task),
        }
    }

    /// The related projects with hits that finished by now plus `grace`, in
    /// working-set order, and what was left out. The rest are cancelled. How
    /// every search ended is recorded as stages of the call:
    /// `related_started`, and for `related_finished` (answered),
    /// `related_failed` and `related_cut_off` (still running at the deadline,
    /// or past RELATED_SEARCH_TIMEOUT) a count and the longest any of them
    /// ran (`<kind>_ms_max`).
    async fn finish_within(mut self, grace: Duration) -> RelatedPassOutcome {
        let deadline = tokio::time::Instant::now() + grace;
        let mut tally = RelatedTally::default();
        let mut found = Vec::new();
        // The task closes the channel once every search has reported, or at
        // once when the working set could not be read.
        let mut closed = false;
        // Take what already finished without waiting, then wait for the rest
        // until the deadline or until every search has reported.
        loop {
            let report = match self.reports.try_recv() {
                Ok(report) => report,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    match tokio::time::timeout_at(deadline, self.reports.recv()).await {
                        Ok(Some(report)) => report,
                        Ok(None) => {
                            closed = true;
                            break;
                        }
                        Err(_) => break,
                    }
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            };
            match report {
                RelatedReport::Started(count) => tally.started = Some(count),
                RelatedReport::Ended {
                    order,
                    outcome,
                    elapsed,
                } => match outcome {
                    RelatedSearchOutcome::Answered(hits) => {
                        tally.finished.add(elapsed);
                        if let Some(hits) = hits {
                            found.push((order, hits));
                        }
                    }
                    RelatedSearchOutcome::Failed => tally.failed.add(elapsed),
                    RelatedSearchOutcome::TimedOut => tally.cut_off.add(elapsed),
                },
            }
        }
        // Searches started but not ended by the deadline are cut off here,
        // having run as long as the pass has.
        let ended = tally.finished.count + tally.failed.count + tally.cut_off.count;
        // What the answer says it left out: a search past its own
        // RELATED_SEARCH_TIMEOUT failed to answer, as any other failure did.
        let skipped = related_skip(
            closed,
            tally.started,
            ended,
            tally.failed.count + tally.cut_off.count,
            grace,
        );
        for _ in ended..tally.started.unwrap_or(ended) {
            tally.cut_off.add(self.started.elapsed());
        }
        tally.record();
        found.sort_by_key(|(order, _)| *order);
        RelatedPassOutcome {
            sections: found.into_iter().map(|(_, hits)| hits).collect(),
            skipped,
            searched: tally.finished.count,
        }
    }
}

/// Why related projects are missing from a search answer: how many of how
/// many (when known), and why. Shown in one line and in the structured
/// `related_projects_skipped` field.
#[derive(Debug, PartialEq, Eq)]
struct RelatedSkip {
    reason: &'static str,
    projects: Option<usize>,
    of: Option<usize>,
    line: String,
}

/// The related sections of one answer, and what was left out.
struct RelatedPassOutcome {
    sections: Vec<RelatedProjectHits>,
    skipped: Option<RelatedSkip>,
    /// How many related projects answered, with hits or without.
    searched: usize,
}

/// What a related pass left out, if anything: the working set unread
/// (`closed` before any plan) or slow, or related projects that did not
/// answer in time or failed.
fn related_skip(
    closed: bool,
    planned: Option<usize>,
    ended: usize,
    failed: usize,
    grace: Duration,
) -> Option<RelatedSkip> {
    let ms = grace.as_millis();
    let Some(planned) = planned else {
        let (reason, why) = if closed {
            ("working_set_unavailable", "could not be read")
        } else {
            ("working_set_not_in_time", "did not load in time")
        };
        return Some(RelatedSkip {
            reason,
            projects: None,
            of: None,
            line: format!(
                "[RELATED_PROJECTS] Related projects were not searched: this session's working set {why}."
            ),
        });
    };
    let late = planned.saturating_sub(ended);
    let (reason, why) = match (late, failed) {
        (0, 0) => return None,
        (_, 0) => (
            "not_in_time",
            format!("no answer within {ms} ms of the primary results"),
        ),
        (0, failed) => ("failed", format!("{failed} failed")),
        (late, failed) => (
            "not_in_time_or_failed",
            format!("{late} gave no answer within {ms} ms of the primary results, {failed} failed"),
        ),
    };
    let left_out = late + failed;
    Some(RelatedSkip {
        reason,
        projects: Some(left_out),
        of: Some(planned),
        line: format!(
            "[RELATED_PROJECTS] {left_out} of {planned} related projects left out: {why}."
        ),
    })
}

/// Say in one line, and in `related_projects_skipped`, what a related pass
/// left out.
/// Whether a search gets the compact answer: results first, and a diagnostic
/// only when something is abnormal. `explain: true`, an `output_format` of
/// `full` named by the caller, and CONTEXTSTREAM_DEBUG keep the complete
/// answer with every diagnostic.
fn search_answer_is_strict(input: &SearchInput) -> bool {
    input.explain != Some(true)
        && !input
            .output_format
            .as_deref()
            .is_some_and(|format| format.eq_ignore_ascii_case("full"))
        && !is_debug_enabled()
}

/// The metadata key that holds a row's place in the API's page while the
/// answer is built. A cut for size keeps only the API's first rows of the
/// page, so `next_offset` can point at the first row it left out and
/// following it returns every row once. Removed before the answer leaves.
const API_ROW_KEY: &str = "_api_row";

/// Mark each row of the API's page with its place in that page. Rows added
/// later (found locally) carry no mark.
fn tag_api_rows(result: &mut SearchResponse) {
    for (index, row) in result.results.iter_mut().enumerate() {
        match row.metadata.as_mut() {
            Some(Value::Object(metadata)) => {
                metadata
                    .entry(API_ROW_KEY.to_string())
                    .or_insert_with(|| Value::from(index as u64));
            }
            Some(_) => {}
            None => row.metadata = Some(serde_json::json!({ API_ROW_KEY: index as u64 })),
        }
    }
}

/// A row's place in the API's page, from its compact copy or its metadata.
fn api_row_of(row: &Value) -> Option<u64> {
    row.get(API_ROW_KEY)
        .or_else(|| {
            row.get("metadata")
                .and_then(|metadata| metadata.get(API_ROW_KEY))
        })
        .and_then(Value::as_u64)
}

/// A row's place in the API's page, from its metadata.
fn api_row_of_result(row: &mcp_types::api::SearchResult) -> Option<u64> {
    row.metadata
        .as_ref()
        .and_then(|metadata| metadata.get(API_ROW_KEY))
        .and_then(Value::as_u64)
}

/// Remove the marks of [`tag_api_rows`] from an answer's rows.
fn strip_api_row_tags(value: &mut Value) {
    let Some(rows) = value.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    for row in rows {
        let Some(object) = row.as_object_mut() else {
            continue;
        };
        object.remove(API_ROW_KEY);
        let empty = match object.get_mut("metadata") {
            Some(Value::Object(metadata)) => {
                metadata.remove(API_ROW_KEY);
                metadata.is_empty()
            }
            _ => false,
        };
        if empty {
            object.remove("metadata");
        }
    }
}

/// Where the page an answer shows starts, and whether a paths page counts
/// files (an exhaustive search does; a ranked search pages its rows and then
/// lists their files). Carried in the structured answer as `_page` until the
/// size cut has run.
const PAGE_KEY: &str = "_page";

/// What a cut for size took out of a page, and where the next page starts so
/// that following `next_offset` returns every row once and ends.
///
/// Rows: the cut keeps the API's first K rows of the page (by their marks)
/// and `next_offset` is the page's offset plus K. Paths: the paths kept are
/// the page's first ones; when the page counts files the next page starts
/// after them, and when it counts rows no offset leads to the paths left
/// out, so the answer gives none and says to ask again with a smaller limit.
fn settle_cut_continuation(
    structured: &mut Value,
    page: &Value,
    rows_before: &[u64],
    paths_before: usize,
) {
    let offset = page["offset"].as_i64().unwrap_or(0).max(0);
    let kept: Vec<u64> = structured
        .get("results")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(api_row_of).collect())
        .unwrap_or_default();
    let omitted_first = rows_before
        .iter()
        .copied()
        .filter(|row| !kept.contains(row))
        .min();
    let Some(object) = structured.as_object_mut() else {
        return;
    };
    if let Some(first_left_out) = omitted_first {
        if first_left_out == 0 {
            // Not even the page's first row survived: no offset makes
            // progress, so none is given.
            object.remove("next_offset");
            object.insert("continuation_unavailable".to_string(), Value::Bool(true));
            return;
        }
        // A kept row at or after the first one left out would come again on
        // the next page: it goes too.
        if let Some(rows) = object.get_mut("results").and_then(Value::as_array_mut) {
            rows.retain(|row| api_row_of(row).is_none_or(|place| place < first_left_out));
        }
        object.insert(
            "next_offset".to_string(),
            Value::from(offset + first_left_out as i64),
        );
        object.insert("has_more".to_string(), Value::Bool(true));
        drop_skipping_cursor(object);
        let left = object
            .get("results")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if let Some(report) = object
            .get_mut("structured_budget")
            .and_then(Value::as_object_mut)
        {
            report.insert(
                "result_rows_omitted".to_string(),
                Value::from(rows_before.len().saturating_sub(left)),
            );
        }
        return;
    }
    let paths_after = object
        .get("paths")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if paths_after < paths_before {
        if let Some(report) = object
            .get_mut("structured_budget")
            .and_then(Value::as_object_mut)
        {
            report.insert(
                "paths_omitted".to_string(),
                Value::from(paths_before - paths_after),
            );
        }
        object.insert("has_more".to_string(), Value::Bool(true));
        drop_skipping_cursor(object);
        if page["paths_count_files"].as_bool() == Some(true) {
            object.insert(
                "next_offset".to_string(),
                Value::from(offset + paths_after as i64),
            );
        } else {
            object.remove("next_offset");
            object.insert(
                "continuation_note".to_string(),
                Value::from(format!(
                    "The paths were cut for size and this page counts rows, not files: ask again with limit={} to page through them.",
                    paths_after.max(1)
                )),
            );
        }
    }
}

/// A refactor cursor starts after the API's whole page: once a cut left
/// rows or paths out it would skip them, so it is not handed on, and the
/// answer says to continue from `next_offset` (or a smaller page) instead.
fn drop_skipping_cursor(object: &mut serde_json::Map<String, Value>) {
    if object.remove("next_cursor").is_some() {
        object.insert(
            "continuation_note".to_string(),
            Value::from(
                "This page was cut for size: the API's cursor would skip the rows left out, so continue from next_offset, or ask again with a smaller limit.",
            ),
        );
    }
}

/// One rendered row of the text answer, if it is added: a row is added when
/// it fits in what is left of the budget.
fn fit_text_row(text_len: usize, line: String, budget: usize, first: bool) -> Option<String> {
    let room = budget.saturating_sub(text_len);
    if line.len() <= room {
        return Some(line);
    }
    if !first {
        return None;
    }
    // The first row of a page is always shown, cut to the room left (and
    // never below a path's worth), so the next offset is past it.
    const ELLIPSIS: &str = "…\n";
    let keep = room.max(TEXT_FIRST_ROW_MIN_BYTES);
    let mut cut = keep.saturating_sub(ELLIPSIS.len()).min(line.len());
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    Some(format!("{}{ELLIPSIS}", line[..cut].trim_end_matches('\n')))
}

/// The least of a first row the text answer shows when its notices already
/// fill the budget.
const TEXT_FIRST_ROW_MIN_BYTES: usize = 300;

/// The number a count answer is: the API's count, else its total, else the
/// number of rows it sent. Never negative.
fn strict_count_answer(count: Option<&Value>, total: Option<&Value>, rows: usize) -> i64 {
    count
        .and_then(Value::as_i64)
        .or_else(|| total.and_then(Value::as_i64))
        .unwrap_or(rows as i64)
        .max(0)
}

/// A compact count answer is its count: one number, in `count` and in
/// `total` (so every reader of the total agrees), and no rows or paths.
fn strict_count_response(result: &mut SearchResponse) {
    let count = result
        .count
        .or(result.total)
        .unwrap_or(result.results.len().max(result.paths.len()) as i64)
        .max(0);
    result.count = Some(count);
    result.total = Some(count);
    result.results.clear();
    result.paths.clear();
}

/// The first line of a compact answer that has rows.
fn strict_results_header(
    total: i64,
    shown: usize,
    count_only: bool,
    lower_bound: bool,
    query: &str,
    mode: &str,
    query_time_ms: Option<i64>,
) -> String {
    let timing = query_time_ms
        .map(|ms| format!(", {ms} ms"))
        .unwrap_or_default();
    let counted = if count_only {
        let at_least = if lower_bound { "At least " } else { "" };
        let noun = if total == 1 { "match" } else { "matches" };
        format!("{at_least}{total} {noun}")
    } else if shown > 0 && (shown as i64) < total {
        format!("{shown} of {total} results")
    } else if total == 1 {
        "1 result".to_string()
    } else {
        format!("{total} results")
    };
    if query.is_empty() {
        return format!("{counted} ({mode}{timing})\n");
    }
    format!("{counted} for \"{query}\" ({mode}{timing})\n")
}

/// Which lane of the API produced an exhaustive or refactor answer, and what
/// its total is worth, read from the answer itself (its account of a scan,
/// its reasons, its lower-bound marks), never from the mode a request named.
/// The refactor lane's own answer carries no mark of its own: it is the one
/// that answers a bare identifier (the API keeps such a query on its lane)
/// with no other lane's account.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AnswerLane {
    /// The literal scan: its account (`literal_match`) and a scan reason.
    /// `complete`: the account says every indexed file was read and the
    /// count is not marked as a lower bound; `files`: the account's count of
    /// the files that hold the text.
    LiteralScan { complete: bool, files: Option<i64> },
    /// The refactor lane's usage lines. `lower_bound`: the answer marks its
    /// total as a lower bound (a `*_lower_bound` reason, a lower-bound count
    /// or a cursor).
    RefactorLines { lower_bound: bool },
    /// One page of rows from the pattern lane or a ranked search (also a
    /// refactor request the API rerouted to one), its rows not all checked
    /// against the query. The pattern lane's total counts that page at most;
    /// a ranked page's total (`ranked`) is the ranking's count of candidates,
    /// a lower bound when the answer says so (`lower_bound`).
    Page { ranked: bool, lower_bound: bool },
}

/// Whether the API's refactor lane keeps `query` (it reroutes every other
/// query to a ranked or pattern search): the API's own rule, after it strips
/// one pair of wrapping quotes. A long option (`--line-buffered`); a
/// qualified name (`Type::member`, `module.member`) that is not a file name;
/// else a bare identifier, maybe after a `$`, `@` or `#`. No white space.
fn api_refactor_lane_keeps(query: &str) -> bool {
    let trimmed = query.trim();
    let normalized = trimmed
        .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
        .trim();
    if normalized.is_empty() || normalized.chars().any(char::is_whitespace) {
        return false;
    }
    let identifier = |segment: &str| {
        let mut chars = segment.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if let Some(option) = normalized.strip_prefix("--") {
        let last = option.chars().last();
        return option
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && option
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            && last.is_some_and(|c| c.is_ascii_alphanumeric());
    }
    let segments: Option<Vec<&str>> = if normalized.contains("::") && !normalized.contains('.') {
        Some(normalized.split("::").collect())
    } else if normalized.contains('.') && !normalized.contains("::") {
        Some(normalized.split('.').collect())
    } else {
        None
    };
    if let Some(segments) = segments {
        if segments.len() >= 2 && segments.iter().all(|segment| identifier(segment)) {
            return !refactor_query_names_a_file(normalized);
        }
        return false;
    }
    if normalized.contains(['/', '\\']) {
        return false;
    }
    identifier(normalized.trim_start_matches(['$', '@', '#']))
}

/// Whether a qualified name is a file name to the API's refactor rule (its
/// extension or name is one the API lists), so the API reroutes it.
fn refactor_query_names_a_file(query: &str) -> bool {
    let lower = query.trim().to_ascii_lowercase();
    let basename = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    if basename.starts_with('.')
        || matches!(
            basename,
            "dockerfile"
                | "makefile"
                | "procfile"
                | "cargo.lock"
                | "cargo.toml"
                | "package.json"
                | "pyproject.toml"
                | "tsconfig.json"
        )
    {
        return true;
    }
    basename.rsplit_once('.').is_some_and(|(_, extension)| {
        matches!(
            extension,
            "c" | "cc"
                | "cpp"
                | "cs"
                | "css"
                | "ex"
                | "exs"
                | "go"
                | "h"
                | "hpp"
                | "html"
                | "java"
                | "js"
                | "json"
                | "jsx"
                | "kt"
                | "kts"
                | "lua"
                | "md"
                | "mjs"
                | "php"
                | "proto"
                | "py"
                | "rb"
                | "rs"
                | "scala"
                | "scss"
                | "sh"
                | "sql"
                | "svelte"
                | "swift"
                | "toml"
                | "ts"
                | "tsx"
                | "vue"
                | "xml"
                | "yaml"
                | "yml"
        )
    })
}

/// Whether a page's reason is one the API's pattern search writes (its
/// `pattern_search` and the exhaustive endpoint's pattern lane), as the API
/// sends it. The BM25 reasons (`bm25_primary`, `bm25_sparse_fallback`) are
/// the refactor lane's own too: a refactor answer is told apart before this
/// is asked, by its query, which the API keeps on that lane.
fn reason_is_the_pattern_lanes(reason: &str) -> bool {
    reason.split('+').any(|part| {
        let part = part.trim();
        part.contains("bm25_primary")
            || part.contains("bm25_sparse_fallback")
            || part.contains("member_path")
            || matches!(
                part,
                "identifier_occurrence_expansion"
                    | "uncommitted_generation_scan"
                    | "project_manifest_lock"
                    | "exhaustive_budget_exhausted"
            )
    })
}

/// The lane an exhaustive or refactor answer came from (see [`AnswerLane`]).
fn answer_lane(result: &SearchResponse, executed_mode: SearchMode, query: &str) -> AnswerLane {
    let reason = result.fallback_reason.as_deref().unwrap_or_default();
    let scan_reason = reason.starts_with("exact_literal")
        || reason.starts_with("literal_fragment")
        || reason.starts_with("literal_scan");
    let lower_bound_mark = result.count_is_lower_bound == Some(true)
        || reason
            .split('+')
            .any(|part| part.trim().ends_with("lower_bound"));
    if let Some(account) = result.literal_match.as_ref().filter(|_| scan_reason) {
        // Only the scan's own total is its account's count: its lines (rows
        // and count), or its files (a `paths` request paged by file). A
        // ranked page beside a literal probe's account totals its candidates.
        let lines = account.get("lines").and_then(Value::as_i64);
        let files = account.get("files").and_then(Value::as_i64);
        let totals: Vec<i64> = [result.total, result.count].into_iter().flatten().collect();
        let scans_total = totals.is_empty()
            || totals.iter().all(|total| *total == 0)
            || totals
                .iter()
                .any(|total| Some(*total) == lines || Some(*total) == files);
        if scans_total {
            let complete = account.get("complete").and_then(Value::as_bool) == Some(true)
                && result.count_is_lower_bound != Some(true);
            return AnswerLane::LiteralScan { complete, files };
        }
    }
    // A query the API keeps on its refactor lane is answered by that lane,
    // whatever reason the lane writes (its fast path's `bm25_primary`
    // included): the API reroutes only the queries it does not keep.
    if executed_mode == SearchMode::Refactor
        && result.literal_match.is_none()
        && api_refactor_lane_keeps(query)
    {
        let lower_bound = lower_bound_mark || result.next_cursor.is_some();
        return AnswerLane::RefactorLines { lower_bound };
    }
    AnswerLane::Page {
        ranked: executed_mode != SearchMode::Exhaustive && !reason_is_the_pattern_lanes(reason),
        lower_bound: lower_bound_mark,
    }
}

/// The format a count sentence is for: rows (no format named, `minimal`,
/// `full`), `paths` or `count`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CountFormat {
    Rows,
    Paths,
    Count,
}

/// What a page lane says of itself after its count.
const PAGE_LANE_NOTE: &str = "one page of rows, not all checked against the query; for every line, search the literal text in quotes with mode=\"exhaustive\"";

/// [`PAGE_LANE_NOTE`] for a `count` answer.
const PAGE_LANE_COUNT_NOTE: &str = "one page of rows, not all checked against the query; for every line, search the literal text in quotes with mode=\"exhaustive\" and output_format=\"count\"";

/// Where a count sentence stands in the text: the first line (and the
/// complete answer's header), the page footer below the rows, or the note of
/// a page past the end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CountPlace {
    Header,
    Footer { offset: i64 },
    PastEnd { offset: i64, limit: Option<i64> },
}

/// What one count sentence is about.
#[derive(Clone, Copy)]
struct CountSentence<'a> {
    lane: AnswerLane,
    format: CountFormat,
    place: CountPlace,
    /// The rows or paths the answer lists.
    shown: usize,
    /// The answer's total (a `count` answer: its count).
    total: i64,
    /// A `paths` answer whose paths the tool took from rows (the API paged
    /// the request by line, not by file).
    paths_from_rows: bool,
    query: &'a str,
    mode: &'a str,
    query_time_ms: Option<i64>,
}

/// The one place that says how many an exhaustive or refactor answer holds,
/// in every format and wherever the text states a total: the first line
/// (and so the complete answer's header), the page footer and the note of a
/// page past the end. "in all", "every" and "N matches" only when the
/// answer states its total complete and exact for the unit named; "at
/// least" on a lower bound; on a page lane, no total beside the rows: one
/// page of rows, not all checked (a ranked count is the ranking's count of
/// candidates). A header and a past-end note end with a new line.
fn count_sentence(sentence: &CountSentence<'_>) -> String {
    let CountSentence {
        lane,
        format,
        place: position,
        shown,
        total,
        paths_from_rows,
        query,
        mode,
        query_time_ms,
    } = *sentence;
    let plural = |n: i64, one: &str, many: &str| {
        if n == 1 {
            one.to_string()
        } else {
            many.to_string()
        }
    };
    let shown = shown as i64;
    let exact = match lane {
        AnswerLane::LiteralScan { complete, .. } => complete,
        AnswerLane::RefactorLines { lower_bound } => !lower_bound,
        AnswerLane::Page { .. } => false,
    };
    let at_least = if exact { "" } else { "at least " };
    let page = matches!(lane, AnswerLane::Page { .. });
    match position {
        CountPlace::Footer { offset } => {
            let rows = if offset > 0 && shown > 0 {
                format!("{}\u{2013}{}", offset + 1, offset + shown)
            } else {
                shown.to_string()
            };
            return if page {
                if offset > 0 && shown > 0 {
                    format!("Showing rows {rows}.")
                } else {
                    format!("Showing {rows} {}.", plural(shown, "row", "rows"))
                }
            } else {
                format!("Showing {rows} of {at_least}{total}.")
            };
        }
        CountPlace::PastEnd { offset, limit } => {
            if page {
                return format!(
                    "Offset {offset} is past the rows this search returned; pass a smaller offset.\n"
                );
            }
            let last_page = limit
                .filter(|limit| *limit > 0 && exact)
                .map(|limit| {
                    format!(
                        " The last page of {limit} starts at offset={}.",
                        (total - 1) / limit * limit
                    )
                })
                .unwrap_or_default();
            return if exact {
                format!(
                    "Offset {offset} is past the end of the {total} results; pass an offset below {total}.{last_page}\n"
                )
            } else {
                format!(
                    "Offset {offset} is past at least {total} results; pass an offset below {total}.\n"
                )
            };
        }
        CountPlace::Header => {}
    }
    let timing = query_time_ms
        .map(|ms| format!(", {ms} ms"))
        .unwrap_or_default();
    // An answer that goes out as its text alone does not repeat the query.
    let place = if query.is_empty() {
        format!("({mode}{timing})")
    } else {
        format!("for \"{query}\" ({mode}{timing})")
    };
    let line = match (lane, format) {
        (AnswerLane::Page { .. }, CountFormat::Rows) => format!(
            "{shown} {} {place}: {PAGE_LANE_NOTE}",
            plural(shown, "row", "rows")
        ),
        (AnswerLane::Page { .. }, CountFormat::Paths) => format!(
            "{shown} {} {place}: the files of {PAGE_LANE_NOTE}",
            plural(shown, "file", "files")
        ),
        (
            AnswerLane::Page {
                ranked: true,
                lower_bound,
            },
            CountFormat::Count,
        ) => format!(
            "{}{total} {} {place}: {RANKED_COUNT_NOTE}",
            if lower_bound { "At least " } else { "" },
            plural(total, "candidate", "candidates")
        ),
        (AnswerLane::Page { .. }, CountFormat::Count) => format!(
            "{total} {} {place}: counted on {PAGE_LANE_COUNT_NOTE}",
            plural(total, "row", "rows")
        ),
        (_, CountFormat::Count) => {
            let counted = format!("{total} {}", plural(total, "match", "matches"));
            if exact {
                format!("{counted} {place}")
            } else {
                format!("At least {counted} {place}")
            }
        }
        (_, CountFormat::Rows) => {
            if shown > 0 && shown < total {
                format!("{shown} of {at_least}{total} results {place}")
            } else {
                format!(
                    "{at_least}{total} {} {place}",
                    plural(total, "result", "results")
                )
            }
        }
        (AnswerLane::RefactorLines { .. }, CountFormat::Paths) => {
            let lines = plural(total, "usage line", "usage lines");
            let files = plural(shown, "file", "files");
            if exact {
                format!("{shown} {files} {place}, with {total} {lines} in all")
            } else {
                format!("{shown} {files} {place}, with at least {total} {lines}")
            }
        }
        (AnswerLane::LiteralScan { files, .. }, CountFormat::Paths) => {
            // The files holding the text: the scan's account says, else the
            // total of a request the API paged by file.
            match files.or((!paths_from_rows).then_some(total)) {
                Some(files) if shown > 0 && shown < files => format!(
                    "{shown} of {at_least}{files} {} {place}",
                    plural(files, "file", "files")
                ),
                Some(files) => format!(
                    "{at_least}{files} {} {place}",
                    plural(files, "file", "files")
                ),
                None => {
                    let lines = plural(total, "matching line", "matching lines");
                    let files = plural(shown, "file", "files");
                    if exact {
                        format!("{shown} {files} {place}, with {total} {lines} in all")
                    } else {
                        format!("{shown} {files} {place}, with at least {total} {lines}")
                    }
                }
            }
        }
    };
    format!("{line}\n")
}

/// The complete answer's header for the same count: [`count_sentence`]
/// after the mark the complete answer opens with.
fn count_sentence_complete_answer(sentence: &CountSentence<'_>) -> String {
    format!("\u{1f50d} {}:\n\n", count_sentence(sentence).trim_end())
}

/// What a ranked page's count is.
const RANKED_COUNT_NOTE: &str = "the ranking's count of candidates, not all checked against the query; for every line, search the literal text in quotes with mode=\"exhaustive\" and output_format=\"count\"";

/// What the structured half says beside the count: a page lane's note
/// (`paths_note`, `count_note` or `page_note`) when the answer has rows.
fn count_note(
    lane: AnswerLane,
    format: CountFormat,
    has_rows: bool,
) -> Option<(&'static str, String)> {
    let AnswerLane::Page { ranked, .. } = lane else {
        return None;
    };
    if !has_rows {
        return None;
    }
    let (key, note) = match format {
        CountFormat::Paths => ("paths_note", format!("the files of {PAGE_LANE_NOTE}")),
        CountFormat::Count if ranked => ("count_note", RANKED_COUNT_NOTE.to_string()),
        CountFormat::Count => ("count_note", format!("counted on {PAGE_LANE_COUNT_NOTE}")),
        CountFormat::Rows => ("page_note", PAGE_LANE_NOTE.to_string()),
    };
    let mut note = note;
    if let Some(first) = note.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    Some((key, format!("{note}.")))
}

/// Whether an answer's total is a lower bound, as its lane says.
fn count_is_lower_bound(lane: AnswerLane) -> bool {
    matches!(
        lane,
        AnswerLane::LiteralScan {
            complete: false,
            ..
        } | AnswerLane::RefactorLines { lower_bound: true }
            | AnswerLane::Page {
                lower_bound: true,
                ..
            }
    )
}

/// What a refactor or pattern search that ran out of time before any row
/// says, in the text and the structured half: not an absence, and how to
/// narrow it.
fn timed_out_note(result: &SearchResponse, mode: &str, query: &str) -> Option<String> {
    let ran_out = result.fallback_reason.as_deref().is_some_and(|reason| {
        reason
            .split('+')
            .any(|part| part.trim().ends_with("budget_exhausted"))
    });
    (ran_out && result.results.is_empty() && result.paths.is_empty()).then(|| {
        format!(
            "The {mode} search for \"{query}\" ran out of time before it returned any row: this is not an absence. Narrow it (a longer or more exact name, file_types, or a project) and search again."
        )
    })
}

/// A compact answer with no rows: one line, and one hint at the mode that
/// answers a different kind of question.
fn strict_no_results_text(query: &str, mode: SearchMode, query_time_ms: Option<i64>) -> String {
    let timing = query_time_ms
        .map(|ms| format!(", {ms} ms"))
        .unwrap_or_default();
    let hint = match mode {
        SearchMode::Keyword | SearchMode::Pattern | SearchMode::Refactor => {
            "Try mode=\"semantic\" if you do not know the exact text.\n"
        }
        SearchMode::Semantic | SearchMode::Hybrid => {
            "Try mode=\"keyword\" for exact text, or mode=\"exhaustive\" for every line.\n"
        }
        _ => "",
    };
    format!(
        "No results for \"{query}\" ({}{timing}).\n{hint}",
        mode.as_str()
    )
}

/// The headline of a compact answer whose own project has no row while
/// other sources returned some: the miss is said of this project, with the
/// sources that returned rows and how many, and no advice to try another
/// mode above rows that answer the query.
fn strict_no_results_here_text(
    query: &str,
    mode: SearchMode,
    query_time_ms: Option<i64>,
    other_sources: &[(String, String)],
) -> String {
    let timing = query_time_ms
        .map(|ms| format!(", {ms} ms"))
        .unwrap_or_default();
    let sources = other_sources
        .iter()
        .map(|(source, rows)| format!("{source} ({rows})"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "No results in this project for \"{query}\" ({}{timing}). Rows came back from: {sources}.\n",
        mode.as_str()
    )
}

/// Whether a mode's rows are matches of the text itself rather than ranked
/// by meaning.
fn mode_matches_text(mode: SearchMode) -> bool {
    matches!(
        mode,
        SearchMode::Exhaustive | SearchMode::Keyword | SearchMode::Pattern | SearchMode::Refactor
    )
}

/// Whether the server's literal account changes how far the answer can be
/// trusted: the scan did not read every file, only a fragment of the query
/// was searched, the match ignored case, or nothing was found. Such an
/// account is said before the rows; a complete scan that found the whole
/// text is said after them.
fn literal_account_is_a_caveat(literal: &Value) -> bool {
    literal.get("complete").and_then(Value::as_bool) != Some(true)
        || literal.get("found").and_then(Value::as_bool) != Some(true)
        || literal.get("whole_query").and_then(Value::as_bool) == Some(false)
        || literal.get("case_sensitive").and_then(Value::as_bool) == Some(false)
}

/// The server's literal account for a compact answer: whether the text was
/// found and whether every file was read, with a statement an agent can read
/// as it is. A complete check keeps the server's statement. An incomplete
/// one that names its reason is said in a sentence with that reason instead
/// of the long caveat, and the sentence keeps what the caveat said about the
/// match: that only a fragment of the query was searched, and that case was
/// ignored. A search by meaning that found no literal match says nothing.
fn strict_literal_match(literal: &Value, mode: SearchMode) -> Option<Value> {
    let found = literal.get("found").and_then(Value::as_bool) == Some(true);
    let complete = literal.get("complete").and_then(Value::as_bool) == Some(true);
    let reason = literal
        .get("incomplete_reason")
        .and_then(Value::as_str)
        .map(|reason| reason.trim().trim_end_matches('.'))
        .filter(|reason| !reason.is_empty());
    if !found && !mode_matches_text(mode) {
        // That a search by meaning found no literal match says nothing about
        // its rows; that some files were never checked does.
        let reason = reason.filter(|_| !complete)?;
        let reason = truncate_json_string(reason, STRICT_CAVEAT_MAX_CHARS - 1);
        let mut compact = serde_json::Map::new();
        compact.insert("found".to_string(), Value::Bool(false));
        compact.insert("complete".to_string(), Value::Bool(false));
        compact.insert(
            "statement".to_string(),
            Value::String(truncate_json_string(
                &format!("Not every file was checked for the exact text. Not searched: {reason}."),
                STRICT_CAVEAT_MAX_CHARS - 1,
            )),
        );
        compact.insert("incomplete_reason".to_string(), Value::from(reason));
        return Some(Value::Object(compact));
    }
    // Only the counts the server sent: a missing one is not a zero.
    let lines = literal.get("lines").and_then(Value::as_i64);
    let files = literal.get("files").and_then(Value::as_i64);
    let partial_query = literal.get("whole_query").and_then(Value::as_bool) == Some(false);
    let fragment = partial_query
        .then(|| literal.get("text").and_then(Value::as_str))
        .flatten();
    let ignoring_case = literal.get("case_sensitive").and_then(Value::as_bool) == Some(false);
    let statement = match reason.filter(|_| !complete) {
        Some(reason) => {
            let what = match fragment {
                Some(fragment) => format!(
                    "the fragment \"{}\" (the whole query was not found)",
                    fragment.chars().take(80).collect::<String>()
                ),
                None if partial_query => {
                    "a fragment of the query (the whole query was not found)".to_string()
                }
                None => "the text".to_string(),
            };
            let how = if ignoring_case { ", ignoring case" } else { "" };
            if found {
                let counted = match (lines, files) {
                    (Some(lines), Some(files)) => {
                        format!("At least {lines} line(s) in at least {files} file(s) contain")
                    }
                    (Some(lines), None) => format!("At least {lines} line(s) contain"),
                    (None, Some(files)) => format!("At least {files} file(s) contain"),
                    (None, None) => "Some searched files contain".to_string(),
                };
                format!("{counted} {what}{how}. Not searched: {reason}.")
            } else {
                format!("No searched file contains {what}{how}. Not searched: {reason}.")
            }
        }
        // A complete check, or an incomplete one that gives no reason of its
        // own: the server's statement says what there is to say.
        None => literal
            .get("statement")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
    };
    let mut compact = serde_json::Map::new();
    compact.insert("found".to_string(), Value::Bool(found));
    compact.insert("complete".to_string(), Value::Bool(complete));
    if found {
        if let Some(lines) = lines {
            compact.insert("lines".to_string(), Value::from(lines));
        }
        if let Some(files) = files {
            compact.insert("files".to_string(), Value::from(files));
        }
    }
    if ignoring_case {
        compact.insert("case_sensitive".to_string(), Value::Bool(false));
    }
    // The API's word that nothing lies outside the index for this search.
    if complete && literal.get("nothing_left_out").and_then(Value::as_bool) == Some(true) {
        compact.insert("nothing_left_out".to_string(), Value::Bool(true));
    }
    // A fragment stood in for the whole query: say which text was searched.
    if literal.get("whole_query").and_then(Value::as_bool) == Some(false) {
        compact.insert("whole_query".to_string(), Value::Bool(false));
        if let Some(text) = literal.get("text") {
            compact.insert("text".to_string(), text.clone());
        }
    }
    // One long caveat does not push the others out: it is cut, with a mark.
    if let Some(reason) = reason.filter(|_| !complete) {
        compact.insert(
            "incomplete_reason".to_string(),
            Value::from(truncate_json_string(reason, STRICT_CAVEAT_MAX_CHARS - 1)),
        );
    }
    if !statement.is_empty() {
        compact.insert(
            "statement".to_string(),
            Value::String(truncate_json_string(
                &statement,
                STRICT_CAVEAT_MAX_CHARS - 1,
            )),
        );
    }
    Some(Value::Object(compact))
}

/// The most characters of one caveat in a compact answer. A longer one is
/// cut and ends in an ellipsis.
const STRICT_CAVEAT_MAX_CHARS: usize = 700;

/// The API's `fallback_reason` parts that name the ordinary way an answer is
/// made, not a fault: the exact scan answered an identifier before the
/// ranking did, the text match ran because the ranking had no row, rows
/// that hold the text were added from the literal scan, a ranking rule or a
/// filter applied. The API sets `fallback_used` for each of them; nothing in
/// them changes how far the rows can be trusted, so the compact answer does
/// not say them. A reason not on this list (an index that could not answer,
/// a timeout, a pattern that was not run, a reason the API adds later) is
/// said. The complete answer (`explain: true`) keeps every reason.
const ROUTINE_FALLBACK_REASONS: &[&str] = &[
    "postgres_identifier_hedge",
    "identifier_fuzzy_suppressed",
    "postgres_ilike_fallback",
    "bm25_identifier_local_expansion",
    "bm25_identifier_assist",
    "identifier_local_expansion",
    "literal_supplement",
    "exact_literal",
    "exact_literal_seed",
    "exact_literal_authority_hit",
    "pattern_exact_literal_seed",
    "pattern_exact_literal_authority_hit",
    "pattern_bm25_backfill",
    "pattern_authoritative_empty",
    "regex_lines",
    "glob_paths",
    "pattern_text",
    "result_deduplication",
    "generated_artifact_filter",
    "memory_path_demotion",
    "auth_code_rerank",
    "ui_bugfix_rerank",
    "backend_trace_seed",
    "bm25_primary",
    "session_recall_hit",
];

/// Reasons on [`ROUTINE_FALLBACK_REASONS`] that are routine only on an
/// answer with no rows. The text match (`postgres_ilike_fallback`) is how a
/// miss is made when the ranking had no row; the API gives the same reason,
/// and nothing else, when its ranking could not be read at all, and then the
/// rows are the weaker text match's: on an answer with rows it is said.
const ROUTINE_ONLY_ON_A_MISS: &[&str] = &["postgres_ilike_fallback"];

/// Whether a fallback the API reports is only the ordinary way its answer
/// was made: every `+`-joined part of the reason is on
/// [`ROUTINE_FALLBACK_REASONS`], and none on [`ROUTINE_ONLY_ON_A_MISS`] when
/// the answer has rows (`has_rows`). A missing or empty reason is not
/// routine: nobody can say what it was.
fn fallback_is_routine(reason: Option<&str>, has_rows: bool) -> bool {
    let Some(reason) = reason.map(str::trim).filter(|reason| !reason.is_empty()) else {
        return false;
    };
    reason.split('+').map(str::trim).all(|part| {
        ROUTINE_FALLBACK_REASONS.contains(&part)
            && !(has_rows && ROUTINE_ONLY_ON_A_MISS.contains(&part))
    })
}

/// A compact answer whose rows are places only: `minimal` (where each row
/// is) and `paths` (the files). These are strict: no `query` echoed in the
/// structured half, a miss in one line, a routine literal account in its
/// counts and one short line, scores to four significant digits.
/// `explain: true` and `full` keep the complete answer.
fn format_is_places(format: Option<&str>) -> bool {
    format.is_some_and(|format| {
        format.eq_ignore_ascii_case("minimal") || format.eq_ignore_ascii_case("paths")
    })
}

/// A compact answer that lists no row's text: `minimal`, `paths` and
/// `count`. The graph's alerts about the matched files are advice for
/// reading the code; such an answer leaves them to the complete one.
fn format_lists_no_text(format: Option<&str>) -> bool {
    format_is_places(format) || format.is_some_and(|format| format.eq_ignore_ascii_case("count"))
}

/// Whether the API's literal account is routine: a complete check of the
/// whole query, in its own case, with nothing left unrun, that found the
/// text or proved it absent, and whose statement is the API's routine
/// wording and nothing else: as the API says (`literal_match.routine`), or,
/// for an API that does not say, by its sentences
/// ([`literal_statement_is_routine`]). Anything
/// else is a caveat and keeps the API's statement in every format: a query
/// that reads as a regex searched as text (the regex was not run), a regex
/// scan, rows from files above the committed index generation, a statement
/// the tool does not know.
fn literal_account_is_routine(literal: &Value) -> bool {
    literal.get("complete").and_then(Value::as_bool) == Some(true)
        && literal.get("whole_query").and_then(Value::as_bool) != Some(false)
        && literal.get("case_sensitive").and_then(Value::as_bool) != Some(false)
        && literal
            .get("incomplete_reason")
            .is_none_or(|reason| reason.is_null())
        && literal
            .get("regex_not_run")
            .is_none_or(|reason| reason.is_null())
        && match literal.get("routine").and_then(Value::as_bool) {
            // The API says whether its statement is the routine wording; the
            // statement must still begin with it, so a cut to the counts
            // can keep whatever it says past it ([`literal_statement_extra`]).
            Some(routine) => {
                routine
                    && literal
                        .get("statement")
                        .and_then(Value::as_str)
                        .is_some_and(|statement| {
                            routine_wording_rest(statement.trim(), literal).is_some()
                        })
            }
            // An API that does not say: its sentences are matched.
            None => literal
                .get("statement")
                .and_then(Value::as_str)
                .is_some_and(|statement| literal_statement_is_routine(statement.trim(), literal)),
        }
}

/// The API's routine statement of a complete literal check, sentence by
/// sentence: every committed indexed file checked like `git grep -F -n`;
/// then the counts (the account's own, exactly, in the query's case, with
/// one of the API's row notes) or the absence; then, optionally, the
/// sentence on files over 5 MiB. Any other wording is not routine.
fn literal_statement_is_routine(statement: &str, literal: &Value) -> bool {
    routine_wording_rest(statement, literal)
        .is_some_and(|rest| rest.is_empty() || left_out_sentence_is_routine(rest))
}

/// What a statement says past the API's routine wording (the coverage
/// sentence, then the counts with a row note, or the absence), trimmed;
/// `None` when it does not begin with that wording.
fn routine_wording_rest<'a>(statement: &'a str, literal: &Value) -> Option<&'a str> {
    const COVERAGE: &str = "Every committed indexed file was checked, like `git grep -F -n`. ";
    const ABSENCE: &str = "No indexed file contains this text, exactly or ignoring case.";
    const ROW_NOTES: &[&str] = &[
        "rows that contain it come first (metadata.literal_match), then files the ranking missed, then rows without it (score below 0.5).",
        "one row per matching line, with its true line number.",
        "one path per file, without line numbers (output_format=minimal gives each matching line with its number).",
    ];
    let body = statement.strip_prefix(COVERAGE)?;
    let found = literal.get("found").and_then(Value::as_bool) == Some(true);
    let rest = if found {
        let lines = literal.get("lines").and_then(Value::as_i64)?;
        let files = literal.get("files").and_then(Value::as_i64)?;
        let counted = format!(
            "{lines} line(s) in {files} file(s) contain the text exactly (case-sensitive); "
        );
        let rest = body.strip_prefix(counted.as_str())?;
        ROW_NOTES.iter().find_map(|note| rest.strip_prefix(note))?
    } else {
        body.strip_prefix(ABSENCE)?
    };
    Some(rest.trim())
}

/// Whether a sentence is the API's line on files over 5 MiB that are never
/// indexed: how many were not indexed and not searched (or listed), or that
/// their count is not known yet.
fn left_out_sentence_is_routine(sentence: &str) -> bool {
    if [
        "Files over 5 MiB are never indexed, and this project's count of them is not known yet.",
        "Tracked files left out by ignore rules are never indexed; this project's count of them is not known yet.",
        "Files over 5 MiB and tracked files left out by ignore rules are never indexed; this project's counts of them are not known yet.",
    ]
    .contains(&sentence)
    {
        return true;
    }
    if let Some((count, rest)) = sentence.split_once(' ') {
        if let Ok(count) = count.parse::<u64>() {
            let (noun, verb) = if count == 1 {
                ("tracked file", "was")
            } else {
                ("tracked files", "were")
            };
            if rest
                == format!("{noun} left out by ignore rules {verb} not indexed and not searched.")
            {
                return true;
            }
        }
    }
    let Some((count, rest)) = sentence.split_once(' ') else {
        return false;
    };
    let Ok(count) = count.parse::<u64>() else {
        return false;
    };
    let (noun, verb) = if count == 1 {
        ("file", "was")
    } else {
        ("files", "were")
    };
    ["searched", "listed"]
        .iter()
        .any(|done| rest == format!("{noun} over 5 MiB {verb} not indexed and not {done}."))
}

/// What the API's statement says lies outside the index (files over 5 MiB
/// are never indexed): the sentence that names them, as the API wrote it.
/// It is all that stands between "no indexed file holds the text" and the
/// files nobody searched, so a routine account cut to its counts keeps it.
fn literal_not_searched(statement: &str) -> Option<String> {
    let mut said = Vec::new();
    let mut rest = statement;
    while !rest.is_empty() {
        let end = rest.find(". ").map_or(rest.len(), |dot| dot + 1);
        let sentence = rest[..end].trim();
        // Files over 5 MiB, and tracked files the client's ignore rules left
        // out: the API's lines about what lies outside the index.
        if sentence.contains("5 MiB") || sentence.contains("left out by ignore rules") {
            said.push(sentence);
        }
        rest = rest[end..].trim_start();
    }
    (!said.is_empty()).then(|| said.join(" "))
}

/// What a routine account's statement says past the routine wording and its
/// lines on what lies outside the index, as the API wrote it: a note the cut
/// to the counts keeps (a routine flag never drops a sentence the tool does
/// not know as routine wording).
fn literal_statement_extra(statement: &str, literal: &Value) -> Option<String> {
    let rest = routine_wording_rest(statement.trim(), literal)?;
    let mut extra = Vec::new();
    let mut left = rest;
    while !left.is_empty() {
        let end = left.find(". ").map_or(left.len(), |dot| dot + 1);
        let sentence = left[..end].trim();
        if !sentence.is_empty() && !left_out_sentence_is_routine(sentence) {
            extra.push(sentence);
        }
        left = left[end..].trim_start();
    }
    (!extra.is_empty()).then(|| extra.join(" "))
}

/// A routine literal account of a `minimal` or `paths` answer: its counts
/// and what lies outside the index, without the statement (the text says it
/// in one line, [`places_literal_line`]). Any other account is kept whole.
fn places_literal_match(mut compact: Value, literal: &Value) -> Value {
    if !literal_account_is_routine(literal) {
        return compact;
    }
    if let Some(object) = compact.as_object_mut() {
        let statement = object.remove("statement");
        let statement = statement.as_ref().and_then(Value::as_str);
        if let Some(sentence) = statement.and_then(literal_not_searched) {
            object.insert("not_searched".to_string(), Value::from(sentence));
        }
        if let Some(note) =
            statement.and_then(|statement| literal_statement_extra(statement, literal))
        {
            object.insert("note".to_string(), Value::from(note));
        }
    }
    compact
}

/// The one line a `minimal` or `paths` answer, or an answer of lines, gives
/// a routine literal account: how many lines and files hold the text (or
/// that none does), that every indexed file was checked, and what lies
/// outside the index. An exhaustive answer (`currency`) says whether that is
/// every match in this checkout as it is now. (An absence in an answer with
/// no rows is said on its no-results line, [`places_no_results_text`].)
fn places_literal_line(compact: &Value, currency: Option<CheckoutCurrency>) -> String {
    let found = compact.get("found").and_then(Value::as_bool) == Some(true);
    let counted = match (
        compact.get("lines").and_then(Value::as_i64),
        compact.get("files").and_then(Value::as_i64),
    ) {
        _ if !found => "No indexed file contains the text".to_string(),
        (Some(lines), Some(files)) => {
            format!("{lines} line(s) in {files} file(s) contain the text")
        }
        (Some(lines), None) => format!("{lines} line(s) contain the text"),
        (None, Some(files)) => format!("{files} file(s) contain the text"),
        (None, None) => "Indexed files contain the text".to_string(),
    };
    // "All" speaks of every file of the checkout: only when nothing lies
    // outside the index.
    let nothing_left_out = compact.get("nothing_left_out").and_then(Value::as_bool) == Some(true);
    let mut line = match currency {
        Some(CheckoutCurrency::Current) if found && nothing_left_out => {
            format!(
                "[LITERAL] All {counted}; {}.",
                currency_words(CheckoutCurrency::Current)
            )
        }
        Some(currency) => format!(
            "[LITERAL] {counted} in the indexed commit; {}.",
            currency_words(currency)
        ),
        None => format!("[LITERAL] {counted}; every indexed file was checked."),
    };
    for key in ["not_searched", "note"] {
        if let Some(sentence) = compact.get(key).and_then(Value::as_str) {
            line.push(' ');
            line.push_str(sentence);
        }
    }
    if says_outside_index_not_searched(compact, currency) {
        line.push(' ');
        line.push_str(OUTSIDE_INDEX_NOT_SEARCHED);
    }
    line
}

/// A `minimal` or `paths` answer with no rows: one line, without an echo of
/// the query or a hint. With a routine literal account that proved the text
/// absent (`absence`), the line says so, and what lies outside the index.
fn places_no_results_text(
    mode: SearchMode,
    query_time_ms: Option<i64>,
    absence: Option<&Value>,
    currency: Option<CheckoutCurrency>,
) -> String {
    let timing = query_time_ms
        .map(|ms| format!(", {ms} ms"))
        .unwrap_or_default();
    let mut line = format!("No results ({}{timing})", mode.as_str());
    match absence {
        Some(compact) => {
            let nothing_left_out =
                compact.get("nothing_left_out").and_then(Value::as_bool) == Some(true);
            match currency {
                Some(CheckoutCurrency::Current) if nothing_left_out => line.push_str(&format!(
                    ": no file has it; {}.",
                    currency_words(CheckoutCurrency::Current)
                )),
                Some(currency) => line.push_str(&format!(
                    ": no indexed file has it; {}.",
                    currency_words(currency)
                )),
                None => line.push_str(": no indexed file has it."),
            }
            for key in ["not_searched", "note"] {
                if let Some(sentence) = compact.get(key).and_then(Value::as_str) {
                    line.push(' ');
                    line.push_str(sentence);
                }
            }
            if says_outside_index_not_searched(compact, currency) {
                line.push(' ');
                line.push_str(OUTSIDE_INDEX_NOT_SEARCHED);
            }
        }
        None => line.push('.'),
    }
    line.push('\n');
    line
}

/// A score of a `minimal` row, to four significant digits: enough to tell
/// neighbouring rows apart (0.42787 and 0.42779, rank-fusion scores such as
/// 0.0163 and 0.0158), and printed as written (12345.6 is 12350, never
/// 12350.000000000002).
fn places_score(score: f64) -> f64 {
    if !score.is_finite() || score == 0.0 {
        return score;
    }
    format!("{score:.3e}").parse().unwrap_or(score)
}

/// Decides whether a row from a linked workspace or a related project is a
/// match of the query, from the row's own text. Those rows are ranked inside
/// their own source, so a score says nothing about the query: a row is shown
/// only when its text holds the query, or, for a question of several words
/// asked by meaning, most of its words.
pub(crate) struct RowVerifier {
    query: String,
    needle: String,
    words: Vec<String>,
    by_meaning: bool,
    pattern: bool,
    /// The query as a regex (a glob is matched against the path), when the
    /// query is a pattern and compiles: a row of a pattern search is listed
    /// when the server says it checked it or the regex matches its text.
    matcher: Option<regex::Regex>,
    glob: bool,
    /// A quoted literal is held as written, never word by word.
    quoted: bool,
}

/// A glob as a regex over a path: `*` within a segment, `**` across them.
fn glob_path_regex(glob: &str) -> Option<regex::Regex> {
    let mut pattern = String::from("(?i)");
    let mut chars = glob.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                pattern.push_str(".*");
            }
            '*' => pattern.push_str("[^/]*"),
            '?' => pattern.push_str("[^/]"),
            ' ' => pattern.push('|'),
            other => pattern.push_str(&regex::escape(&other.to_string())),
        }
    }
    regex::Regex::new(&pattern).ok()
}

/// Words that say nothing about what a question is looking for.
const ROW_VERIFIER_STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "does", "how", "what", "where",
    "when", "which", "who", "why", "are", "was", "were", "has", "have", "each", "all", "any",
    "its", "can", "not", "use", "used", "using", "is", "in", "of", "to", "on", "at", "by", "it",
    "do", "we", "or", "as", "an", "be", "if", "no", "so", "up", "my", "me",
];

impl RowVerifier {
    pub(crate) fn new(query: &str, mode: SearchMode) -> Self {
        let literal = quoted_literal(query);
        let quoted = literal.is_some() && mode_matches_text(mode);
        let needle = literal
            .unwrap_or_else(|| query.trim().to_string())
            .to_lowercase();
        let mut words: Vec<String> = needle
            .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
            .filter(|word| word.chars().count() >= 2 && !ROW_VERIFIER_STOPWORDS.contains(word))
            .map(str::to_string)
            .collect();
        words.sort();
        words.dedup();
        // Only a query written as a pattern is matched as one: plain words
        // sent to pattern mode are text to find.
        let kind = classify_query(query);
        let pattern = mode == SearchMode::Pattern && kind.is_pattern();
        let glob = pattern && kind == QueryKind::Glob;
        let matcher = if !pattern {
            None
        } else if glob {
            glob_path_regex(query)
        } else {
            regex::Regex::new(query.trim()).ok()
        };
        Self {
            query: query.to_string(),
            needle,
            words,
            by_meaning: !mode_matches_text(mode),
            pattern,
            matcher,
            glob,
            quoted,
        }
    }

    /// The same check for rows a search in another mode answered: a related
    /// project can answer in its own mode.
    pub(crate) fn for_mode(&self, mode: SearchMode) -> Self {
        Self::new(&self.query, mode)
    }

    /// The row's true line and the line of text that makes it a match, or
    /// `None` when nothing shows that it is one. `None` does not say the
    /// row is not a match: a row can have no text here, or match by meaning
    /// in words the query does not use. The answer counts such rows as not
    /// shown; it never calls them "no match".
    pub(crate) fn verified(
        &self,
        hit: &mcp_types::api::SearchResult,
    ) -> Option<(Option<i64>, String)> {
        // The row's text: its content, else its snippet, else its title. An
        // empty content does not hide a snippet.
        let (text, is_content) = [
            (hit.content.as_deref(), true),
            (hit.snippet.as_deref(), false),
            (hit.title.as_deref(), false),
        ]
        .into_iter()
        .find_map(|(text, is_content)| {
            text.filter(|text| !text.trim().is_empty())
                .map(|text| (text, is_content))
        })
        .unwrap_or(("", false));
        let metadata = hit.metadata.as_ref();
        // The row's line, wherever the API put it.
        let row_line = hit.start_line.or_else(|| {
            metadata
                .and_then(|metadata| metadata.get("start_line"))
                .and_then(Value::as_i64)
        });
        // Content starts at its own first line, which the API states when it
        // differs from the row's. A snippet is counted from its first line
        // only when the API states where it starts.
        let stated_start = metadata
            .and_then(|metadata| metadata.get("content_start_line"))
            .and_then(Value::as_i64);
        let lines: Vec<&str> = text.lines().collect();
        let lowered: Vec<String> = lines.iter().map(|line| line.to_lowercase()).collect();
        let shown = |index: Option<usize>| match index {
            Some(index) => {
                let line = lines[index].trim().chars().take(140).collect::<String>();
                let number = match (is_content, stated_start) {
                    (true, start) => start.or(row_line).map(|first| first + index as i64),
                    (false, Some(start)) => Some(start + index as i64),
                    (false, None) if index == 0 => row_line,
                    (false, None) => None,
                };
                (number, line)
            }
            None => (row_line, String::new()),
        };
        let first_with_text = lines.iter().position(|line| !line.trim().is_empty());
        // The line that holds most of the query's words; of equals, the
        // first that has text. `None` when no line holds one.
        let best_by_words = || {
            lowered
                .iter()
                .enumerate()
                .filter(|(index, _)| !lines[*index].trim().is_empty())
                .map(|(index, line)| {
                    let hits = self
                        .words
                        .iter()
                        .filter(|word| line.contains(word.as_str()))
                        .count();
                    (hits, std::cmp::Reverse(index))
                })
                .max()
                .filter(|(hits, _)| *hits > 0)
                .map(|(_, std::cmp::Reverse(index))| index)
        };
        let label = metadata
            .and_then(|metadata| metadata.get("literal_match"))
            .and_then(Value::as_str);
        // The server checked the row and it does not hold the text.
        if label == Some("none") {
            return None;
        }
        if !self.needle.is_empty() && !self.pattern {
            if let Some(index) = lowered.iter().position(|line| line.contains(&self.needle)) {
                return Some(shown(Some(index)));
            }
        }
        // The server checked the row: the whole text, in another case, a
        // fragment of it, or its path.
        let checked_by_server = label
            .is_some_and(|label| matches!(label, "exact" | "ignoring_case" | "fragment" | "path"));
        if checked_by_server {
            return Some(shown(best_by_words().or(first_with_text)));
        }
        let path = hit.file_path.as_deref().unwrap_or_default();
        // A pattern is matched by the server, or by the pattern itself: a row
        // with no word from the server and no match of the regex is not
        // listed, nor is one whose words merely sit on separate lines.
        if self.pattern {
            let verified_by_server = metadata
                .and_then(|metadata| metadata.get("literal_verified"))
                .and_then(Value::as_bool)
                == Some(true);
            if verified_by_server {
                return Some(shown(first_with_text));
            }
            let matcher = self.matcher.as_ref()?;
            if !self.glob {
                if let Some(index) = lines.iter().position(|line| matcher.is_match(line)) {
                    return Some(shown(Some(index)));
                }
            }
            return matcher.is_match(path).then(|| shown(first_with_text));
        }
        let path = path.to_lowercase();
        // A query that is a path, or names one.
        if self.needle.chars().count() >= 3 && path.contains(&self.needle) {
            return Some(shown(first_with_text));
        }
        // Quoted text is found as written or not at all.
        if self.quoted || self.words.len() < 2 {
            return None;
        }
        let held = self
            .words
            .iter()
            .filter(|word| {
                path.contains(word.as_str())
                    || lowered.iter().any(|line| line.contains(word.as_str()))
            })
            .count();
        // Exact text of several words: every word, somewhere in the row.
        // Asked by meaning: most of the question's words (at least two, and
        // three in five).
        let enough = if self.by_meaning {
            held >= 2 && held * 5 >= self.words.len() * 3
        } else {
            held == self.words.len()
        };
        if !enough {
            return None;
        }
        Some(shown(best_by_words().or(first_with_text)))
    }
}

/// What a compact answer needs to know about the search it answers.
struct StrictAnswer<'a> {
    /// The caller left the mode to the tool.
    mode_auto_selected: bool,
    requested_mode: SearchMode,
    executed_mode: SearchMode,
    /// The format the caller named, if any.
    output_format: Option<&'a str>,
    /// The project that was searched: a row says its project only when it
    /// is another one.
    project_id: Option<String>,
    /// The one line about linked workspaces and related projects that were
    /// searched and held no match.
    searched_also: Option<String>,
    /// Why the answer may not hold this checkout's own edits, if it may not.
    checkout_note: Option<&'a str>,
    /// The checkout the answer is about is the index's: no uncommitted
    /// change ([`checkout_is_clean`]) and its HEAD the commit the index holds
    /// ([`head_is_indexed_commit`]).
    checkout_clean: bool,
    /// The name a callers question the tool routed to keyword asks about:
    /// the note that its search looked for the name is kept, whatever mode
    /// answered.
    callers_name: Option<&'a str>,
    /// The answer goes out as its text alone (places, a count, lines).
    text_only: bool,
    /// How many first rows carry all of their code
    /// ([`mcp_types::Config::search_full_code_rows`]); `None`: every row.
    full_code_rows: Option<usize>,
}

/// A git read for a decision that must be current: one at most 2 s old,
/// else one made now that must finish by `deadline` (and kept for the next
/// caller). `None` when git fails or the read does not finish in time. Never the
/// older read [`cached_git_output`] can give while it refreshes: a change
/// made since then would not show.
fn current_git_output(
    folder_path: &str,
    kind: &'static str,
    args: &'static [&'static str],
    deadline: Instant,
) -> Option<Vec<u8>> {
    let folder = std::fs::canonicalize(folder_path)
        .unwrap_or_else(|_| PathBuf::from(folder_path))
        .to_string_lossy()
        .to_string();
    let key = (folder.clone(), kind.to_string());
    if let Ok(cache) = git_output_cache().lock() {
        if let Some(entry) = cache
            .get(&key)
            .filter(|entry| entry.refreshed_at.elapsed() <= Duration::from_secs(2))
        {
            return entry.stdout.clone();
        }
    }
    let read_at = Instant::now();
    let stdout = run_git_output_until(&folder, args, deadline);
    if let Ok(mut cache) = git_output_cache().lock() {
        let newer = cache
            .get(&key)
            .is_some_and(|entry| entry.refreshed_at > read_at);
        if !newer {
            let in_flight = cache.get(&key).is_some_and(|entry| entry.in_flight);
            cache.insert(
                key,
                CachedGitOutput {
                    stdout: stdout.clone(),
                    refreshed_at: read_at,
                    in_flight,
                },
            );
        }
    }
    stdout
}

/// Whether the checkout an answer is about has no uncommitted change, by its
/// git status (`git status --porcelain`, untracked files included), read now
/// or at most 2 s ago ([`current_git_output`]): only then has the service
/// nothing of this checkout's own to confirm. False when it has changes,
/// when the read does not finish in 300 ms, when the folder is no git
/// checkout, or when this process may not read it.
#[cfg(test)]
fn checkout_is_clean(folder: Option<&str>, local_files_allowed: bool) -> bool {
    folder
        .filter(|_| local_files_allowed)
        .and_then(|folder| checkout_status_now(folder, Instant::now() + Duration::from_millis(300)))
        == Some(true)
}

/// Whether a checkout has no uncommitted change by its git status read now
/// or at most 2 s ago ([`current_git_output`]), finished by `deadline`;
/// `None` when the folder is no git checkout or git does not answer in time.
fn checkout_status_now(folder: &str, deadline: Instant) -> Option<bool> {
    if !Path::new(folder).is_dir() {
        return None;
    }
    current_git_output(
        folder,
        "status",
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        deadline,
    )
    .map(|stdout| stdout.is_empty())
}

/// A checkout's state as git says it now (or at most 2 s ago), read off the
/// async workers: whether it has no uncommitted change, and whether its HEAD
/// is the commit the index holds ([`head_is_indexed_commit_by`]). `None` for
/// either when nobody could tell: git did not answer in time, the folder is
/// no checkout, or (for HEAD) the API names no commit to compare with.
async fn checkout_state_now(
    folder: Option<String>,
    indexed_commit: Option<String>,
) -> (Option<bool>, Option<bool>) {
    let Some(folder) = folder else {
        return (None, None);
    };
    tokio::task::spawn_blocking(move || {
        // The two git reads share one 300 ms deadline.
        let deadline = Instant::now() + Duration::from_millis(300);
        let clean = checkout_status_now(&folder, deadline);
        let head = clean
            .and_then(|_| head_is_indexed_commit_by(&folder, indexed_commit.as_deref(), deadline));
        (clean, head)
    })
    .await
    .unwrap_or((None, None))
}

/// Whether a checkout's HEAD is the commit the index holds, as the API
/// names it ([`indexed_commit_of`]). False when the API names
/// none: a branch level with its own upstream is usually not what the index
/// holds, one behind it may be older than the index, and the upstream ref is
/// never fetched, so nothing says HEAD is the indexed commit and the note
/// stays. False too when git cannot say in time.
#[cfg(test)]
fn head_is_indexed_commit(folder: &str, indexed_commit: Option<&str>) -> bool {
    head_is_indexed_commit_by(
        folder,
        indexed_commit,
        Instant::now() + Duration::from_millis(300),
    ) == Some(true)
}

/// [`head_is_indexed_commit`], its git read finished by `deadline`.
/// [`head_is_indexed_commit`] as compared: `None` when nobody compared (no
/// commit named, or the HEAD read did not finish by `deadline`).
fn head_is_indexed_commit_by(
    folder: &str,
    indexed_commit: Option<&str>,
    deadline: Instant,
) -> Option<bool> {
    let indexed = indexed_commit
        .map(str::trim)
        .filter(|sha| !sha.is_empty())?;
    current_git_output(folder, "head", &["rev-parse", "HEAD"], deadline)
        .map(|head| String::from_utf8_lossy(&head).trim() == indexed)
}

/// The service did not say it searched the checkout the caller named.
const CHECKOUT_UNCONFIRMED_NOTE: &str = "The service did not confirm it searched this checkout's uncommitted changes; these results come from the committed index.";

/// Why an answer may not hold this checkout's own edits: files changed here
/// that were not indexed before the search (`drift_note` says how many), and
/// a service that did not confirm it searched the checkout. `None` when the
/// checkout has no change, or its changes were indexed and the checkout was
/// confirmed.
fn checkout_caveat(
    drift_note: Option<&str>,
    drift_indexed: bool,
    checkout_confirmed: bool,
) -> Option<String> {
    let drift_note = drift_note?;
    let mut caveat = None;
    if !drift_indexed {
        caveat = append_note(caveat, drift_note);
    }
    if !checkout_confirmed {
        caveat = append_note(caveat, CHECKOUT_UNCONFIRMED_NOTE);
    }
    caveat
}

fn json_is(value: Option<&Value>, expected: bool) -> bool {
    value.and_then(Value::as_bool) == Some(expected)
}

/// The row metadata a caller acts on: whether the row holds the query, the
/// other places a collapsed duplicate stands for, where the row's content
/// starts when that is not the row's line, and what the server did not
/// check. The rest is the index's own bookkeeping.
const KEPT_ROW_METADATA: &[&str] = &[
    "duplicate_count",
    // Which lane of a degraded answer the row came from.
    "lexical_sparse_fallback",
    "literal_match",
    "duplicate_locations",
    "content_start_line",
    "exact_search_only",
];

/// Where a row came from when it is not a row of the API: the tool found it
/// itself in the local checkout (`local_ripgrep`, `local_filesystem`). Such
/// a row has no score of the API's. A row of the API whose text was read
/// again from the local file is still the API's row.
fn row_local_source(metadata: Option<&Value>) -> Option<&str> {
    metadata
        .and_then(|metadata| metadata.get("source"))
        .and_then(Value::as_str)
        .filter(|source| matches!(*source, "local_ripgrep" | "local_filesystem"))
}

/// One row of a compact answer: its file and line, its symbol, its text
/// when the row carries text (not in `minimal`, which is where a row is and
/// no more, on a hosted server and on a local checkout alike), and a score
/// only when `with_score`. The line and the project are taken from the
/// row's metadata when the API put them there. A row the server did not
/// check against the query says so (`unverified`). `location` repeats the
/// file and line, and `id` and the rest of the metadata are the index's
/// own; they stay in the complete answer.
fn strict_result_row(
    row: &Value,
    answer: &StrictAnswer<'_>,
    with_score: bool,
    lacks_tells_apart: bool,
) -> Value {
    let Some(source) = row.as_object() else {
        return row.clone();
    };
    let api_row = api_row_of(row);
    let minimal = answer
        .output_format
        .is_some_and(|format| format.eq_ignore_ascii_case("minimal"));
    let has_path = source
        .get("file_path")
        .and_then(Value::as_str)
        .is_some_and(|path| !path.trim().is_empty());
    if !has_path {
        // A memory row is left as it is: one whose breadcrumb says so, or,
        // in `minimal`, which has no breadcrumb, whose location is
        // `memory://<kind>/<id>` (as `memory_row_kind` knows it). Any other
        // row without a path is known by its location, which it keeps; in
        // `minimal` it carries no text, as a row with a path does not.
        let memory = source
            .get("breadcrumb")
            .and_then(Value::as_str)
            .and_then(memory_kind_prefix)
            .is_some()
            || source
                .get("location")
                .and_then(Value::as_str)
                .is_some_and(|location| location.trim().starts_with("memory://"));
        let mut kept = source.clone();
        if kept
            .get("file_path")
            .and_then(Value::as_str)
            .is_some_and(|path| path.trim().is_empty())
        {
            kept.remove("file_path");
        }
        if minimal && !memory {
            for key in ["content", "snippet", "end_line", "title"] {
                kept.remove(key);
            }
        }
        return Value::Object(kept);
    }
    let metadata = source.get("metadata").and_then(Value::as_object);
    let has_text = |key: &str| {
        source
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty())
    };
    let mut compact = serde_json::Map::new();
    for key in [
        "file_path",
        "start_line",
        "end_line",
        "breadcrumb",
        "content",
        "snippet",
        "title",
        "origin",
    ] {
        match source.get(key) {
            Some(Value::Null) | None => {}
            Some(Value::String(text)) if text.is_empty() => {}
            // The default origin is the server's index.
            Some(Value::String(origin)) if key == "origin" && origin == "server_index" => {}
            // `minimal` is where a row is, without its text.
            // A title can hold a line of source: in `minimal` it is text too.
            Some(_) if minimal && matches!(key, "content" | "snippet" | "end_line" | "title") => {}
            // An end line says where content stops: without content it says nothing.
            Some(_) if key == "end_line" && !has_text("content") => {}
            Some(value) => {
                compact.insert(key.to_string(), value.clone());
            }
        }
    }
    // A breadcrumb says what the row's path does not.
    let past_path = match (
        compact.get("breadcrumb").and_then(Value::as_str),
        compact.get("file_path").and_then(Value::as_str),
    ) {
        (Some(breadcrumb), Some(path)) => breadcrumb_past_path(breadcrumb, path),
        _ => None,
    };
    match past_path {
        Some(rest) if rest.is_empty() => {
            compact.remove("breadcrumb");
        }
        Some(rest) => {
            compact.insert("breadcrumb".to_string(), Value::from(rest));
        }
        None => {}
    }
    // The line, wherever the API put it.
    if !compact.contains_key("start_line") {
        if let Some(line) = metadata
            .and_then(|metadata| metadata.get("start_line"))
            .filter(|line| !line.is_null())
        {
            compact.insert("start_line".to_string(), line.clone());
        }
    }
    // The project of a row from another project.
    let project = source
        .get("project_id")
        .and_then(Value::as_str)
        .or_else(|| {
            metadata
                .and_then(|metadata| metadata.get("project_id"))
                .and_then(Value::as_str)
        });
    if let Some(project) = project {
        if answer.project_id.as_deref() != Some(project) {
            compact.insert("project_id".to_string(), Value::from(project));
        }
    }
    let mut kept = serde_json::Map::new();
    for key in KEPT_ROW_METADATA {
        if let Some(value) = metadata
            .and_then(|metadata| metadata.get(*key))
            .filter(|value| !value.is_null())
        {
            kept.insert((*key).to_string(), value.clone());
        }
    }
    // What the server's check found, as it sent it. Only a row it did not
    // check is `unverified`; one it checked and found without the text says
    // so in `literal_match: "none"`.
    match row_check(source.get("metadata")) {
        RowCheck::Unchecked => {
            kept.insert("literal_verified".to_string(), Value::Bool(false));
            compact.insert("unverified".to_string(), Value::Bool(true));
        }
        // Checked and found without the words: said once (`literal_match:
        // "none"`), and only where another row of the page holds them.
        RowCheck::Lacks if !lacks_tells_apart => {
            kept.remove("literal_match");
        }
        RowCheck::Lacks | RowCheck::Holds | RowCheck::Unknown => {}
    }
    if !kept.is_empty() {
        compact.insert("metadata".to_string(), Value::Object(kept));
    }
    // A row the tool found itself says so, and carries no score: the score
    // in it is not the API's.
    let local_source = row_local_source(source.get("metadata"));
    if let Some(local) = local_source {
        compact.insert("source".to_string(), Value::from(local));
    }
    if with_score && local_source.is_none() {
        if let Some(score) = source.get("score").filter(|score| score.is_number()) {
            compact.insert("score".to_string(), score.clone());
        }
    }
    if let Some(place) = api_row {
        compact.insert(API_ROW_KEY.to_string(), Value::from(place));
    }
    Value::Object(compact)
}

/// A compact answer's structured budget report, kept only when the budget
/// left rows out (a cut of a row's text shows in the row itself).
fn drop_routine_budget_report(structured: &mut Value) {
    let Some(object) = structured.as_object_mut() else {
        return;
    };
    let left_rows_out = object
        .get("structured_budget")
        .and_then(|report| report.get("result_rows_omitted"))
        .and_then(Value::as_u64)
        .is_some_and(|rows| rows > 0);
    if !left_rows_out {
        object.remove("structured_budget");
    }
}

/// The note of a routine switch from semantic to hybrid (a question about
/// where code is): an answer that is its text names the mode that ran
/// instead.
const SEMANTIC_PREFERS_HYBRID_NOTE: &str = "Semantic mode query looked like a code-location/bugfix question; used hybrid for faster and more precise code retrieval.";

/// The private key a cached answer that is its text alone carries, so a
/// repeat goes out as its text too. Removed before the answer leaves.
const TEXT_ONLY_CACHE_KEY: &str = "_text_is_the_answer";

/// A row's code as the text previews it: its first four lines, at most 300
/// characters, trimmed.
fn code_preview(content: &str) -> String {
    let preview: String = content.trim().chars().take(300).collect();
    preview.lines().take(4).collect::<Vec<_>>().join("\n")
}

/// What a breadcrumb says past the row's own path: `services > webhook >
/// deliver.go > fn addDefaultHeaders` of `services/webhook/deliver.go` is
/// `fn addDefaultHeaders` (empty for the file itself). `None` when its
/// first parts are not the path's own, and then it is kept whole.
fn breadcrumb_past_path(breadcrumb: &str, file_path: &str) -> Option<String> {
    let parts: Vec<&str> = breadcrumb.split(" > ").map(str::trim).collect();
    let path: Vec<&str> = file_path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let (file_name, directories) = path.split_last()?;
    let at = parts.iter().position(|part| part == file_name)?;
    directories
        .ends_with(&parts[..at])
        .then(|| parts[at + 1..].join(" > "))
}

/// The commit the index holds, to compare a checkout's HEAD with: the
/// remote head of the branch the index follows, when the API says the index
/// holds it now (`canonical.state == "current"`). Not `source_commit_sha`,
/// the commit of the last row indexed (file provenance, not a HEAD). `None`
/// otherwise, and then nobody can compare.
fn indexed_commit_of(trust: &mcp_types::api::SearchIndexTrustEnvelope) -> Option<String> {
    trust
        .canonical
        .as_ref()
        .filter(|canonical| canonical.state == "current")
        .and_then(|canonical| canonical.head_sha.clone())
        .map(|sha| sha.trim().to_string())
        .filter(|sha| !sha.is_empty())
}

/// Whether an exhaustive answer says anything of a checkout: when the
/// session names one, or the service confirmed it holds one.
fn checkout_clause_applies(folder_known: bool, service_confirmed: bool) -> bool {
    folder_known || service_confirmed
}

/// A statement as an answer that goes out as its text alone says it: its
/// pointer to a row field (`metadata.literal_match`) that such an answer
/// does not send is left out.
fn text_alone_statement(statement: &str) -> String {
    statement.replace(" (metadata.literal_match)", "")
}

/// What an exhaustive answer that matches this checkout (`Current`,
/// `Synced`) says when the API has not said nothing lies outside the index
/// and no line names what does: files may lie outside it (an ignored-file
/// count nobody reported) and were not searched. In the words the opt-in
/// exhaustive rule of the session-start text reads ("not searched"), so an
/// agent checks locally then.
const OUTSIDE_INDEX_NOT_SEARCHED: &str =
    "Files outside the index were not counted and not searched.";

/// Whether an exhaustive answer that matches this checkout must say that
/// files outside the index were not searched ([`OUTSIDE_INDEX_NOT_SEARCHED`]).
fn says_outside_index_not_searched(compact: &Value, currency: Option<CheckoutCurrency>) -> bool {
    matches!(
        currency,
        Some(CheckoutCurrency::Current | CheckoutCurrency::Synced)
    ) && compact.get("nothing_left_out").and_then(Value::as_bool) != Some(true)
        && compact
            .get("not_searched")
            .and_then(Value::as_str)
            .is_none()
}

/// Whether an exhaustive answer is complete for the checkout as it is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckoutCurrency {
    /// The index is the checkout: its HEAD is the indexed commit with no
    /// uncommitted change (by its git status), or the service confirmed it
    /// searched this checkout's own state.
    Current,
    /// The checkout has uncommitted changes the index does not hold.
    Changed,
    /// The checkout has uncommitted changes, and the service confirmed it
    /// holds this checkout as synced: the sync bridge may have synced them.
    ChangedSynced,
    /// The checkout's HEAD is another commit than the indexed one.
    OtherCommit,
    /// The service confirmed it holds this checkout as synced (the sync
    /// bridge's heartbeat). A hosted server cannot see uncommitted changes,
    /// so it says only that.
    Synced,
    /// Nobody can tell (a hosted session the service did not confirm).
    Unknown,
}

fn checkout_currency(
    worktree_dirty: Option<bool>,
    changed_files_seen: bool,
    commit_match: Option<bool>,
    service_confirmed: bool,
) -> CheckoutCurrency {
    if worktree_dirty == Some(true) || changed_files_seen {
        if service_confirmed {
            CheckoutCurrency::ChangedSynced
        } else {
            CheckoutCurrency::Changed
        }
    } else if commit_match == Some(false) {
        CheckoutCurrency::OtherCommit
    } else if commit_match == Some(true) && worktree_dirty == Some(false) {
        CheckoutCurrency::Current
    } else if service_confirmed {
        CheckoutCurrency::Synced
    } else {
        CheckoutCurrency::Unknown
    }
}

/// The words an exhaustive answer's literal line ends with: complete for
/// this checkout, or why a caller should check again. `of_rows`: said of
/// lines found (else of a miss).
fn currency_words(currency: CheckoutCurrency) -> &'static str {
    match currency {
        CheckoutCurrency::Current => {
            "the index is this checkout's HEAD, with no uncommitted changes"
        }
        CheckoutCurrency::Changed => "this checkout's uncommitted changes were not searched",
        CheckoutCurrency::ChangedSynced => {
            "this checkout's uncommitted changes may not have been searched"
        }
        CheckoutCurrency::OtherCommit => "this checkout's HEAD is not the indexed commit",
        CheckoutCurrency::Unknown => "not known whether this checkout matches the index",
        CheckoutCurrency::Synced => "the service confirmed it holds this checkout as synced",
    }
}

/// The compact answer made from the complete one: the results, how many
/// there are and where the next page starts, the mode that ran when it is
/// not the one asked for, the literal account, and of the diagnostics only
/// those that say something is abnormal. Anything this function does not
/// know is kept, so a section of content is never dropped here.
fn strict_search_structured(mut complete: Value, answer: &StrictAnswer<'_>) -> Value {
    let Some(object) = complete.as_object_mut() else {
        return complete;
    };
    let explainability = object.remove("search_explainability");
    // Low confidence is said when the server checked the top row and it
    // does not hold the text; a low score alone does not say that.
    // (A top row the server says it did not check is no match it vouches
    // for either.)
    let top_metadata = object
        .get("results")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("metadata"));
    let top_row_checked_without_text = top_metadata
        .and_then(|metadata| metadata.get("literal_match"))
        .and_then(Value::as_str)
        == Some("none")
        || top_metadata
            .and_then(|metadata| metadata.get("literal_verified"))
            .and_then(Value::as_bool)
            == Some(false);
    let low_confidence = top_row_checked_without_text
        && explainability
            .as_ref()
            .and_then(|explain| explain.get("top_result_confidence_band"))
            .and_then(Value::as_str)
            == Some("low");

    // Said by every answer and true of nearly all: nothing to act on.
    for key in [
        "skills_enrichment",
        "memory_inclusion",
        "why_this_result",
        "index_generation",
        "index_source",
        "result_generation_min",
        "result_generation_max",
        // A ranking hint from the checkout's activity, not a fact about the
        // answer.
        "hot_path_hint",
    ] {
        object.remove(key);
    }
    // A fallback the server used is said; that none was used is not, and
    // neither is one that is only the ordinary way the answer was made.
    // Whether the answer has rows: its rows, its paths, or a count or total
    // above zero.
    let has_rows = ["results", "paths"].iter().any(|key| {
        object
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(|rows| !rows.is_empty())
    }) || ["count", "total"]
        .iter()
        .any(|key| object.get(*key).and_then(Value::as_i64).unwrap_or(0) > 0);
    let fallback_said = json_is(object.get("fallback_used"), true)
        && !fallback_is_routine(
            object.get("fallback_reason").and_then(Value::as_str),
            has_rows,
        );
    if !fallback_said {
        object.remove("fallback_used");
        object.remove("fallback_reason");
    }
    // So is a degraded answer (a fallback ranking), and only then.
    if !json_is(object.get("degraded"), true) {
        object.remove("degraded");
        object.remove("degradation_reason");
    }
    // Why a scope is not valid is said with it.
    if !json_is(object.get("scope_valid"), false) {
        object.remove("scope_reason");
    }
    // What the tool itself did to get this answer: another mode answered
    // because the first failed or timed out, the checkout was not confirmed.
    let fallback_note = explainability
        .as_ref()
        .and_then(|explain| explain.get("fallback_note"))
        .and_then(Value::as_str)
        .filter(|note| !note.trim().is_empty());
    // A routine switch from semantic to hybrid in an answer that is its text:
    // the header names the mode that ran.
    let routine_switch = |note: &&str| answer.text_only && *note == SEMANTIC_PREFERS_HYBRID_NOTE;
    if let Some(note) = fallback_note
        .filter(|_| answer.executed_mode != answer.requested_mode)
        .filter(|note| !routine_switch(note))
    {
        object.insert("mode_note".to_string(), Value::from(note));
    } else if let Some(note) = answer
        .callers_name
        .map(callers_name_note)
        .filter(|note| fallback_note.is_some_and(|said| said.contains(note.as_str())))
    {
        // Keyword answered as asked, for the name a routed callers question
        // asks about while the header quotes the question: the note says so.
        object.insert("mode_note".to_string(), Value::from(note));
    }
    // The files changed in this checkout since the index was built: how
    // many, and the first of them, without their timestamps.
    if let Some(dirty) = object.remove("session_dirty_files") {
        let count = dirty.get("count").and_then(Value::as_u64).unwrap_or(0);
        if count > 0 {
            let first: Vec<Value> = dirty
                .get("files")
                .and_then(Value::as_array)
                .map(|files| {
                    files
                        .iter()
                        .filter_map(|file| file.get("display_path").cloned())
                        // Only paths inside the checkout: never an absolute one.
                        .filter(|path| {
                            path.as_str()
                                .is_some_and(|path| !Path::new(path).is_absolute())
                        })
                        .take(3)
                        .collect()
                })
                .unwrap_or_default();
            object.insert(
                "local_changes".to_string(),
                serde_json::json!({"count": count, "files": first}),
            );
        }
    }
    // Kept only when they say something is abnormal.
    let repair_says_something = object.get("active_index_repair").is_some_and(|repair| {
        json_is(repair.get("attempted"), true)
            || repair
                .get("post_search_background_reingest")
                .is_some_and(|note| !note.is_null())
    });
    if !repair_says_something {
        object.remove("active_index_repair");
    }
    let scope_is_ok = object.get("scope_reliability").is_none_or(|scope| {
        json_is(scope.get("usable"), true)
            && match scope.get("reason").and_then(Value::as_str) {
                Some("ok") => true,
                // What the service did not confirm is this checkout's own
                // uncommitted changes: a clean checkout has none.
                Some("checkout_not_attested") => answer.checkout_clean,
                _ => false,
            }
    });
    if scope_is_ok {
        object.remove("scope_reliability");
    } else if format_is_places(answer.output_format) {
        // A places answer carries the reason; the text says the rest.
        if let Some(scope) = object.get_mut("scope_reliability") {
            let reason = scope.get("reason").cloned().unwrap_or(Value::Null);
            *scope = serde_json::json!({ "reason": reason });
        }
    }
    let scope_was_repaired = object.get("scope_diagnostics").is_some_and(|scope| {
        json_is(scope.get("scope_valid"), false)
            || json_is(scope.get("remediation_attempted"), true)
    });
    if !scope_was_repaired {
        object.remove("scope_diagnostics");
    }
    if json_is(object.get("scope_valid"), true) {
        object.remove("scope_valid");
    }
    if object.get("project_index_state").and_then(Value::as_str) == Some("ready") {
        object.remove("project_index_state");
    }
    let project_corrected = json_is(object.get("explicit_project_autocorrected"), true)
        || object.contains_key("original_project_id");
    if !project_corrected {
        for key in [
            "requested_explicit_project_id",
            "effective_explicit_project_id",
            "explicit_project_autocorrected",
            "resolved_project_id",
        ] {
            object.remove(key);
        }
    }
    if object
        .get("resolution_rank")
        .is_none_or(|rank| rank.is_null() || rank.as_i64() == Some(0))
    {
        object.remove("resolution_rank");
    }
    if !json_is(object.get("has_more"), true) {
        object.remove("has_more");
    }
    // A linked workspace is named only when it was not searched: it could
    // not be read, or it shares no code.
    if let Some(Value::Array(workspaces)) = object.get_mut("linked_workspaces") {
        workspaces.retain(|workspace| {
            workspace
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status != "ok")
                || json_is(workspace.get("include_code"), false)
        });
    }
    let format = answer.output_format.unwrap_or_default();
    let paths_answer = format.eq_ignore_ascii_case("paths");
    let count_answer = format.eq_ignore_ascii_case("count");
    let places = format_is_places(answer.output_format);
    // A compact answer does not echo the query (the call that asked holds
    // it) nor the time taken (the text's first line says it).
    object.remove("query");
    object.remove("query_time_ms");
    if format_lists_no_text(answer.output_format) {
        object.remove("graph_signals");
    }
    for key in [
        "linked_workspaces",
        "linked_results",
        "related_project_results",
        "paths",
    ] {
        // A paths answer with no path says so with an empty list.
        if key == "paths" && paths_answer {
            continue;
        }
        if object
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            object.remove(key);
        }
    }

    match object.remove("literal_match") {
        Some(literal) if literal.is_object() => {
            if let Some(compact) = strict_literal_match(&literal, answer.executed_mode) {
                let compact = if places {
                    places_literal_match(compact, &literal)
                } else {
                    compact
                };
                object.insert("literal_match".to_string(), compact);
            }
        }
        Some(other) if !other.is_null() => {
            object.insert("literal_match".to_string(), other);
        }
        _ => {}
    }

    // The rows. A paths answer is its paths, a count answer its count.
    let has_rows = object
        .get("results")
        .and_then(Value::as_array)
        .is_some_and(|rows| !rows.is_empty());
    if paths_answer {
        let rows = match object.remove("results") {
            Some(Value::Array(rows)) => rows,
            _ => Vec::new(),
        };
        let notes = strict_path_notes(&rows, answer.project_id.as_deref());
        if !notes.is_empty() {
            object.insert("path_notes".to_string(), Value::Array(notes));
        }
        if !object.contains_key("paths") {
            object.insert("paths".to_string(), Value::Array(Vec::new()));
        }
    } else if count_answer {
        // The count is the answer, whatever else the API sent with it: the
        // API's count, else its total, else the rows it sent. A row is not
        // a count, and a second number beside the count is not said.
        let rows = match object.remove("results") {
            Some(Value::Array(rows)) => rows.len(),
            _ => 0,
        };
        let count = strict_count_answer(object.get("count"), object.get("total"), rows);
        object.insert("count".to_string(), Value::from(count));
        object.remove("total");
        if !json_is(object.get("has_more"), true) {
            object.remove("next_offset");
        }
    } else if let Some(Value::Array(rows)) = object.get_mut("results") {
        // A score is shown only when it tells rows apart: when the rows
        // ranked by text or meaning differ by a fifth of the top score or
        // more. It is shown as the API gave it.
        let ranked = !matches!(
            answer.executed_mode,
            SearchMode::Exhaustive | SearchMode::Pattern | SearchMode::Refactor
        );
        // Only the API's own scores: a row the tool found itself has none.
        let scores: Vec<f64> = rows
            .iter()
            .filter(|row| row_local_source(row.get("metadata")).is_none())
            .filter_map(|row| row.get("score").and_then(Value::as_f64))
            .collect();
        let top = scores.iter().copied().fold(f64::MIN, f64::max);
        let bottom = scores.iter().copied().fold(f64::MAX, f64::min);
        let with_score = ranked && scores.len() >= 2 && top > 0.0 && (top - bottom) >= top * 0.2;
        // A row's mark that it lacks the words tells it apart only from a row
        // of the page that holds them (as the text marks it).
        let lacks_tells_apart = rows
            .iter()
            .any(|row| row_check(row.get("metadata")) == RowCheck::Holds);
        for (index, row) in rows.iter_mut().enumerate() {
            *row = strict_result_row(row, answer, with_score, lacks_tells_apart);
            // A score to four significant digits.
            if let Some(score) = row.get_mut("score").filter(|score| score.is_f64()) {
                if let Some(rounded) = score.as_f64().map(places_score) {
                    *score = Value::from(rounded);
                }
            }
            // Past the first rows the setting names, a row's code is the
            // preview the text shows.
            if answer.full_code_rows.is_some_and(|first| index >= first) {
                if let Some(Value::String(content)) = row.get_mut("content") {
                    *content = code_preview(content);
                }
            }
        }
    }

    if let Some(Value::Array(signals)) = object.get_mut("graph_signals") {
        for signal in signals.iter_mut() {
            let Some(source) = signal.as_object() else {
                continue;
            };
            let mut compact = serde_json::Map::new();
            for key in ["file_path", "line", "kind", "severity", "summary"] {
                if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
                    compact.insert(key.to_string(), value.clone());
                }
            }
            *signal = Value::Object(compact);
        }
    }

    if answer.mode_auto_selected || answer.executed_mode != answer.requested_mode {
        object.insert(
            "mode".to_string(),
            Value::from(answer.executed_mode.as_str()),
        );
    }
    if low_confidence && has_rows && mode_matches_text(answer.executed_mode) {
        object.insert("confidence".to_string(), Value::from("low"));
    }
    if let Some(line) = answer.searched_also.as_deref() {
        object.insert("searched_also".to_string(), Value::from(line));
    }
    if let Some(note) = answer.checkout_note {
        object.insert("checkout_note".to_string(), Value::from(note));
    }
    // One long caveat does not push the others out: it is cut, with a mark.
    for key in [
        "searched_also",
        "checkout_note",
        "mode_note",
        "fallback_reason",
        "scope_reason",
        "scope_widened",
    ] {
        if let Some(Value::String(text)) = object.get_mut(key) {
            if text.chars().count() > STRICT_CAVEAT_MAX_CHARS {
                *text = truncate_json_string(text, STRICT_CAVEAT_MAX_CHARS - 1);
            }
        }
    }
    complete
}

/// Whether a note of the "Also searched" line says its source was not
/// searched: not read (not in time, not from this region, not at all), or
/// it shares no code. The absence of rows from such a source is not an
/// answer.
fn source_was_not_read(note: &str) -> bool {
    note.contains("(not read") || note.contains("(shares no code)")
}

/// What a compact answer says that changes how far its rows can be
/// trusted, read from its structured form: one line each. The text prints
/// every one of them before its first row, so a client that gets the text
/// alone (stdio) is told what the structured answer tells.
fn strict_trust_notices(compact: &Value) -> Vec<String> {
    let mut notices = Vec::new();
    let text_of = |key: &str| compact.get(key).and_then(Value::as_str);
    if json_is(compact.get("fallback_used"), true) {
        notices.push(format!(
            "[FALLBACK] The server answered from a fallback ({}).",
            text_of("fallback_reason").unwrap_or("it gave no reason")
        ));
    }
    if json_is(compact.get("degraded"), true) {
        notices.push(format!(
            "[DEGRADED] The server's answer is degraded, so rows can be missing or out of order: {}",
            text_of("degradation_reason").unwrap_or("it gave no reason")
        ));
    }
    if let Some(state) = text_of("project_index_state") {
        notices.push(format!(
            "[INDEX] The project's index is {state}: rows can be missing or behind the code."
        ));
    }
    if json_is(compact.get("scope_valid"), false) {
        notices.push(format!(
            "[SCOPE] The requested scope is not valid ({}).",
            text_of("scope_reason").unwrap_or("no reason given")
        ));
    }
    if let Some(reason) = compact
        .get("scope_reliability")
        .and_then(|scope| scope.get("reason"))
        .and_then(Value::as_str)
    {
        notices.push(match reason {
            "checkout_not_attested" => CHECKOUT_UNCONFIRMED_NOTE.to_string(),
            "other_project_scope" => {
                "[SCOPE] These rows come from another project than the one asked for.".to_string()
            }
            "workspace_scope" => {
                "[SCOPE] These rows come from the whole workspace, not from one project."
                    .to_string()
            }
            "scope_mismatch_reindexing" => {
                "[SCOPE] The index did not match the requested scope and is being rebuilt."
                    .to_string()
            }
            "scope_invalid" => "[SCOPE] The requested scope is not valid.".to_string(),
            other => format!("[SCOPE] The scope of this answer is not as asked ({other})."),
        });
    }
    for key in ["checkout_note", "mode_note"] {
        if let Some(note) = text_of(key) {
            notices.push(note.to_string());
        }
    }
    if let Some(repair) = compact.get("active_index_repair") {
        let note = repair
            .get("post_search_background_reingest")
            .and_then(Value::as_str);
        notices.push(match note {
            Some(note) => format!("[INDEX] {note}"),
            None => format!(
                "[INDEX] The index was repaired before this search ({}): {}.",
                repair
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("no reason given"),
                if json_is(repair.get("complete"), true) {
                    "it finished"
                } else {
                    "it did not finish, so rows can be behind the code"
                }
            ),
        });
    }
    if text_of("confidence") == Some("low") {
        // Which of the two the server said of the top row, when the row is
        // still in the answer.
        let top = compact
            .get("results")
            .and_then(Value::as_array)
            .and_then(|rows| rows.first())
            .and_then(|row| row.get("metadata"));
        notices.push(
            match row_check(top) {
                RowCheck::Lacks => {
                    "[CONFIDENCE] Low: the server checked the top row and it does not hold the text."
                }
                RowCheck::Unchecked => {
                    "[CONFIDENCE] Low: the server did not check the top row against the query."
                }
                _ => {
                    "[CONFIDENCE] Low: the server found the top row does not hold the text, or did not check it."
                }
            }
            .to_string(),
        );
    }
    if let Some(changes) = compact.get("local_changes") {
        let files = changes
            .get("files")
            .and_then(Value::as_array)
            .map(|files| {
                files
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        notices.push(format!(
            "[LOCAL] {} file(s) changed in this checkout: {files}.",
            changes.get("count").and_then(Value::as_u64).unwrap_or(0)
        ));
    }
    notices
}

/// The one line of a compact answer about what else was searched: how many
/// related projects held no match (the API returned no row for them), and
/// what there is to say of each other source: a linked workspace with no
/// match, one that was not read, rows that are not shown. "No match" is
/// said only of a source the API returned nothing for.
/// In a places answer (`places`) the line ends with the hint alone.
fn searched_also_line(
    related_without_match: usize,
    notes: &[String],
    places: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    match related_without_match {
        0 => {}
        1 => parts.push("1 related project (no match)".to_string()),
        count => parts.push(format!("{count} related projects (no match)")),
    }
    parts.extend(notes.iter().cloned());
    if parts.is_empty() {
        return None;
    }
    let mut line = format!("Also searched: {}.", parts.join("; "));
    if notes.iter().any(|note| note.contains("not shown")) {
        line.push_str(if places {
            " explain: true lists the rows not shown."
        } else {
            " Rows not shown did not show a match in their text; explain: true lists them."
        });
    }
    Some(line)
}

fn append_related_skip(text: &mut String, structured: &mut Value, skipped: Option<&RelatedSkip>) {
    let Some(skipped) = skipped else {
        return;
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&skipped.line);
    text.push('\n');
    if let Some(object) = structured.as_object_mut() {
        object.insert(
            "related_projects_skipped".to_string(),
            serde_json::json!({
                "reason": skipped.reason,
                "projects": skipped.projects,
                "of": skipped.of,
            }),
        );
    }
}

fn related_hit_snippet(hit: &mcp_types::api::SearchResult) -> String {
    hit.content
        .as_deref()
        .or(hit.snippet.as_deref())
        .or(hit.title.as_deref())
        .and_then(|content| content.lines().map(str::trim).find(|line| !line.is_empty()))
        .map(|line| line.chars().take(140).collect::<String>())
        .unwrap_or_default()
}

/// Append the related-project section to the readable and structured output.
/// With a `verifier` (the compact answer) a row is listed only when its own
/// text shows it is a match, with that line and its number. Rows that are
/// not listed are never called "no match": the returned notes say, per
/// project, how many rows are not shown. A project that counted matches
/// without rows (a count or paths answer) is listed with its count.
#[cfg(test)]
fn append_related_project_results(
    text: &mut String,
    structured: &mut Value,
    sections: &[RelatedProjectHits],
    verifier: Option<&RowVerifier>,
) -> Vec<String> {
    append_related_project_results_in_format(text, structured, sections, verifier, None)
}

/// [`append_related_project_results`] in the answer's format: a `count`
/// answer gives each project's count and no row; `paths` and `minimal` list
/// where a row is, with no code.
fn append_related_project_results_in_format(
    text: &mut String,
    structured: &mut Value,
    sections: &[RelatedProjectHits],
    verifier: Option<&RowVerifier>,
    format: Option<&str>,
) -> Vec<String> {
    let format = format.map(|format| format.trim().to_ascii_lowercase());
    let list_rows = format.as_deref() != Some("count");
    let row_text = !matches!(format.as_deref(), Some("count" | "paths" | "minimal"));
    // `minimal` and `paths` are places only: the section is its projects and
    // rows, without the bounded-lookup advice of a search that ran in the
    // mode it was asked in, or the closing hint.
    let places = matches!(format.as_deref(), Some("paths" | "minimal"));
    let note_of = |section: &RelatedProjectHits| {
        section
            .fallback
            .as_deref()
            .map(str::trim)
            .filter(|why| !(places && *why == BOUNDED_IDENTIFIER_NOTE))
            .map(str::to_string)
    };
    let mut listed = String::new();
    let mut payload = Vec::new();
    let mut notes = Vec::new();
    let (mut not_shown_projects, mut not_shown_rows) = (0usize, 0usize);
    for section in sections {
        let mut rows = String::new();
        let mut hits = Vec::new();
        // Rows are checked in the mode that answered this project.
        let section_verifier = verifier.map(|verifier| verifier.for_mode(section.executed_mode));
        for hit in &section.hits {
            let (line, snippet) = match section_verifier.as_ref() {
                Some(verifier) => match verifier.verified(hit) {
                    Some(verified) => verified,
                    None => continue,
                },
                None => (hit.start_line, related_hit_snippet(hit)),
            };
            let location = match (hit.file_path.as_deref(), line) {
                (Some(path), Some(line)) => format!("{path}:{line}"),
                (Some(path), None) => path.to_string(),
                _ => hit.location.clone().unwrap_or_else(|| hit.id.clone()),
            };
            // A row the server did not check against the query says so.
            let unverified = row_is_regex_unchecked(hit);
            let mark = if unverified {
                format!(" {UNCHECKED_ROW_LABEL}")
            } else if row_lacks_text(hit) {
                format!(" {LACKS_TEXT_ROW_LABEL}")
            } else {
                String::new()
            };
            let snippet = if row_text { snippet } else { String::new() };
            if snippet.is_empty() {
                rows.push_str(&format!("    {location}{mark}\n"));
            } else {
                rows.push_str(&format!("    {location}  {snippet}{mark}\n"));
            }
            let mut entry = serde_json::json!({
                "file_path": hit.file_path,
                "start_line": line,
            });
            if row_text {
                entry["snippet"] = Value::from(snippet);
            }
            if unverified {
                entry["unverified"] = Value::Bool(true);
            }
            hits.push(entry);
        }
        // A count answer: the project's count, and no row.
        if !list_rows {
            hits.clear();
            rows.clear();
        }
        let not_shown = section.hits.len() - hits.len();
        if not_shown > 0 && list_rows {
            if places {
                // A places answer counts them in one note, below.
                not_shown_projects += 1;
                not_shown_rows += not_shown;
            } else {
                notes.push(format!(
                    "related project {}: {not_shown} row(s) not shown",
                    section.project.name
                ));
            }
        }
        // Rows were returned and none is listed: the note above says so.
        if list_rows && verifier.is_some() && hits.is_empty() && !section.hits.is_empty() {
            continue;
        }
        let shown_here = if hits.len() < section.total && !hits.is_empty() {
            format!(", {} shown here", hits.len())
        } else {
            String::new()
        };
        // A project that answered from a fallback says so beside its rows.
        let answered = note_of(section)
            .map(|why| {
                format!(
                    " [answered by {}: {}]",
                    section.executed_mode.as_str(),
                    truncate_json_string(&why, 200)
                )
            })
            .unwrap_or_default();
        listed.push_str(&format!(
            "  {} ({}): {} hit(s){shown_here}{answered}\n",
            section.project.name, section.project.id, section.total
        ));
        listed.push_str(&rows);
        let mut entry = serde_json::json!({
            "project_id": section.project.id,
            "project_name": section.project.name,
            "total": section.total,
            "results": hits,
        });
        if let Some(why) = note_of(section) {
            entry["mode"] = Value::from(section.executed_mode.as_str());
            entry["mode_note"] = Value::from(truncate_json_string(&why, 200));
        }
        payload.push(entry);
    }
    if !payload.is_empty() {
        if places {
            text.push_str("\n[RELATED_PROJECTS] Also found in related projects:\n");
            text.push_str(&listed);
        } else {
            text.push_str(
                "\n[RELATED_PROJECTS] Also found in related projects of this session (the primary project's results come first):\n",
            );
            text.push_str(&listed);
            text.push_str("Search one related project fully with project_id=<its id>.\n");
        }
        if let Some(object) = structured.as_object_mut() {
            object.insert("related_project_results".to_string(), Value::Array(payload));
        }
    }
    if not_shown_projects > 0 {
        notes.push(format!(
            "{not_shown_projects} related project{} ({not_shown_rows} row(s) not shown)",
            if not_shown_projects == 1 { "" } else { "s" }
        ));
    }
    notes
}

/// Only the primary API search can enter Explore. Local work, graph
/// questions (including their name-based fallback) and secondary searches
/// have their own contracts. Memory here includes inferred memory intent.
fn explore_project(
    enabled: bool,
    auto: bool,
    mode: SearchMode,
    project: Option<Uuid>,
    params: &SearchParams,
    graph_question: bool,
) -> Option<Uuid> {
    project.filter(|_| {
        enabled
            && auto
            && mode != SearchMode::Team
            && !graph_question
            && params.cursor.is_none()
            && params.offset.unwrap_or(0) == 0
            && params.include_memory == Some(false)
    })
}

/// Older deployments can reject the endpoint or its parameters. A refused
/// key, an inaccessible project or a malformed query must still surface.
fn explore_can_fall_back(error: &Error) -> bool {
    let Error::Http {
        status, message, ..
    } = error
    else {
        return matches!(error, Error::Timeout(_));
    };
    match *status {
        405 | 408 | 500..=599 => return true,
        401..=403 | 429 => return false,
        400..=499 => {}
        _ => return false,
    }
    let message = message.trim().to_ascii_lowercase();
    if *status == 404
        && (error.is_route_not_found()
            || matches!(
                message.as_str(),
                "not found" | "404 not found" | "404 page not found"
            )
            || message.contains("route not found")
            || message.contains("endpoint not found")
            || (message.contains("cannot post") && message.contains("/search/explore")))
    {
        return true;
    }
    let mentions = |words: &[&str]| words.iter().any(|word| message.contains(word));
    mentions(&[
        "unsupported",
        "not supported",
        "no longer supported",
        "unknown",
        "unrecognized",
        "unexpected",
        "not allowed",
    ]) && mentions(&[
        "parameter",
        "field",
        "argument",
        "auto_mode",
        "search_type",
        "route",
        "endpoint",
        "/search/explore",
    ])
}

const EXPLORE_FALLBACK_NOTE: &str =
    "Server auto search (/search/explore) was unavailable. Used client routing.";

async fn run_explore(
    client: &ContextStreamClient,
    mut params: SearchParams,
) -> Result<(SearchResponse, SearchMode, Option<String>)> {
    // Surrounding quotes are tool syntax. Use the same normalized literal
    // as keyword, and keep it for the one completeness attempt on a miss.
    let quoted_params = extract_quoted_literal(&params.query).map(|literal| {
        params.query = literal;
        params.clone()
    });
    let (answer, mode) =
        tokio::time::timeout(HYBRID_FAST_FALLBACK, client.search_explore_once(params))
            .await
            .map_err(|_| Error::Timeout(HYBRID_FAST_FALLBACK.as_secs()))??;
    let result = normalize_response(answer);
    let executed = mode
        .as_deref()
        .and_then(SearchMode::parse)
        .unwrap_or(SearchMode::Auto);
    let mut note = scope_remediation_note(&result);

    if let Some(exhaustive) = quoted_params {
        note = append_note(note, "Normalized surrounding quotes before auto search.");
        if result.scope_is_valid() && !response_has_hits(&result) {
            // Call the endpoint directly so its own client mode retries
            // cannot turn an empty literal into a broader search.
            if let Ok(page) =
                execute_api_search_attempt(client, SearchMode::Exhaustive, exhaustive).await
            {
                if response_has_hits(&page) {
                    note = append_note(note, "Auto search returned no results. Retried exhaustive search for complete literal coverage.");
                    return Ok((page, SearchMode::Exhaustive, note));
                }
            }
        }
    }
    Ok((result, executed, note))
}

/// The note of a routed callers question's keyword search: which name it
/// looked for. The compact answer keeps it even when keyword answered as
/// asked, since the header quotes the question and the rows are the name's.
fn callers_name_note(name: &str) -> String {
    format!("Searched keyword for `{name}`, the name the callers question asks about.")
}

/// `keyword_name`: the name a callers question the auto mode routed to
/// keyword asks about (`search_structure::callers_keyword_name`); the keyword
/// search looks for it instead of the question as written.
async fn run_search_for_mode(
    client: &ContextStreamClient,
    requested_mode: SearchMode,
    params: SearchParams,
    original_query: &str,
    keyword_name: Option<&str>,
    allow_broad_fallbacks: bool,
) -> Result<(SearchResponse, SearchMode, Option<String>)> {
    let normalized_retry_query = normalized_symbol_retry_query(original_query);
    // Surrounding quotes are caller syntax for an exact literal; they are not
    // part of the literal sent to the keyword index. Normalizing before the
    // primary request avoids paying for a guaranteed quoted miss followed by
    // the same keyword request without quotes.
    let quoted_keyword_literal = (requested_mode == SearchMode::Keyword)
        .then(|| extract_quoted_literal(original_query))
        .flatten();
    // A single unquoted identifier uses the server's bounded keyword lane.
    // That lane races sparse retrieval with exact definition/content lookup:
    // an entirely empty sparse result retains full exact recall, while fuzzy
    // sub-token noise gets a short absence budget and is suppressed. Treat an
    // empty response as terminal for this fast request instead of silently
    // serializing exhaustive + keyword + refactor calls. Callers that require
    // a complete occurrence or structural proof can request exhaustive or
    // refactor explicitly. Quoted literals keep their existing completeness
    // fallback, and memory/cursor requests retain their established routing.
    let bounded_identifier_keyword_path = requested_mode == SearchMode::Keyword
        && quoted_keyword_literal.is_none()
        && params.cursor.is_none()
        && params.include_memory != Some(true)
        && is_identifier_query(&normalized_retry_query);
    let symbol_anchor_terms = extract_symbol_anchor_terms(&normalized_retry_query);
    let strict_symbol_first_pass = looks_like_symbol_anchor_query(&normalized_retry_query);

    // Route to the appropriate search endpoint.
    // Client routing, including compatibility fallback, uses concrete endpoints.
    let semantic_prefers_hybrid = requested_mode == SearchMode::Semantic
        && prefers_hybrid_for_code_location_query(original_query);
    let (mut result, mut executed_mode, mut mode_fallback_note) = match requested_mode {
        SearchMode::Auto => {
            return Err(Error::Validation(
                "client routing requires a concrete search mode".into(),
            ));
        }
        SearchMode::Hybrid => {
            if strict_symbol_first_pass {
                if let Ok(keyword_attempt) =
                    execute_api_search_attempt(client, SearchMode::Keyword, params.clone()).await
                {
                    if response_has_hits(&keyword_attempt)
                        && response_has_symbol_anchor_match(&keyword_attempt, &symbol_anchor_terms)
                    {
                        (
                            keyword_attempt,
                            SearchMode::Keyword,
                            Some(
                                "Hybrid query looked symbol-heavy; used strict keyword first-pass and kept anchor-aligned matches."
                                    .to_string(),
                            ),
                        )
                    } else if let Ok(refactor_attempt) =
                        execute_api_search_attempt(client, SearchMode::Refactor, params.clone())
                            .await
                    {
                        if response_has_hits(&refactor_attempt) {
                            (
                                refactor_attempt,
                                SearchMode::Refactor,
                                Some(
                                    "Hybrid query looked symbol-heavy; keyword first-pass was weak, so refactor search was used for symbol coverage."
                                        .to_string(),
                                ),
                            )
                        } else {
                            let hybrid_attempt = execute_api_search_attempt(
                                client,
                                SearchMode::Hybrid,
                                params.clone(),
                            )
                            .await?;
                            (
                                hybrid_attempt,
                                SearchMode::Hybrid,
                                Some(
                                    "Hybrid query looked symbol-heavy; strict keyword/refactor pass had no anchor hits, so hybrid fallback was used."
                                        .to_string(),
                                ),
                            )
                        }
                    } else {
                        let hybrid_attempt =
                            execute_api_search_attempt(client, SearchMode::Hybrid, params.clone())
                                .await?;
                        (
                            hybrid_attempt,
                            SearchMode::Hybrid,
                            Some(
                                "Hybrid query looked symbol-heavy; strict first-pass fell back to hybrid."
                                    .to_string(),
                            ),
                        )
                    }
                } else {
                    let hybrid_attempt =
                        execute_api_search_attempt(client, SearchMode::Hybrid, params.clone())
                            .await?;
                    (
                        hybrid_attempt,
                        SearchMode::Hybrid,
                        Some(
                            "Hybrid query looked symbol-heavy; strict keyword first-pass failed and fell back to hybrid."
                                .to_string(),
                        ),
                    )
                }
            } else {
                let (resp, note) = hybrid_with_fast_fallback(client, params.clone()).await?;
                let executed = if note.is_some() {
                    SearchMode::Semantic
                } else {
                    SearchMode::Hybrid
                };
                (normalize_response(resp), executed, note)
            }
        }
        SearchMode::Semantic => {
            if semantic_prefers_hybrid {
                let attempt =
                    execute_api_search_attempt(client, SearchMode::Hybrid, params.clone()).await?;
                (
                    attempt,
                    SearchMode::Hybrid,
                    Some(SEMANTIC_PREFERS_HYBRID_NOTE.to_string()),
                )
            } else {
                let attempt =
                    execute_api_search_attempt(client, SearchMode::Semantic, params.clone())
                        .await?;
                (attempt, SearchMode::Semantic, None)
            }
        }
        SearchMode::Keyword => {
            let mut keyword_params = params.clone();
            if let Some(literal) = quoted_keyword_literal.as_ref() {
                keyword_params.query = literal.clone();
            } else if let Some(name) = keyword_name {
                keyword_params.query = name.to_string();
            }
            let attempt =
                execute_api_search_attempt(client, SearchMode::Keyword, keyword_params).await?;
            let note = if quoted_keyword_literal.is_some() {
                Some("Normalized surrounding quotes before exact keyword search.".to_string())
            } else if let Some(name) = keyword_name {
                Some(callers_name_note(name))
            } else if bounded_identifier_keyword_path {
                Some(BOUNDED_IDENTIFIER_NOTE.to_string())
            } else {
                None
            };
            (attempt, SearchMode::Keyword, note)
        }
        SearchMode::Pattern => {
            let attempt =
                execute_api_search_attempt(client, SearchMode::Pattern, params.clone()).await?;
            (attempt, SearchMode::Pattern, None)
        }
        SearchMode::Exhaustive => {
            let attempt =
                execute_api_search_attempt(client, SearchMode::Exhaustive, params.clone()).await?;
            (attempt, SearchMode::Exhaustive, None)
        }
        SearchMode::Refactor => {
            let attempt =
                execute_api_search_attempt(client, SearchMode::Refactor, params.clone()).await?;
            (attempt, SearchMode::Refactor, None)
        }
        SearchMode::Team => {
            match execute_api_search_attempt(client, SearchMode::Team, params.clone()).await {
                Ok(attempt) => (attempt, SearchMode::Team, None),
                Err(err) if should_fallback_from_team_error(&err) => {
                    let attempt =
                        execute_api_search_attempt(client, SearchMode::Hybrid, params.clone())
                            .await?;
                    (
                    attempt,
                    SearchMode::Hybrid,
                    Some(
                        "Team mode is unavailable for this workspace; fell back to hybrid search."
                            .to_string(),
                    ),
                )
                }
                Err(err) => return Err(err),
            }
        }
        SearchMode::Crawl => {
            let attempt =
                execute_api_search_attempt(client, SearchMode::Crawl, params.clone()).await?;
            (attempt, SearchMode::Crawl, None)
        }
        // Guided mode is handled by `SearchTool::execute_guided_search`
        // before this server-routing helper. Keep a safe raw-search fallback
        // for any future internal caller that bypasses that short-circuit.
        SearchMode::Guided => {
            let attempt =
                execute_api_search_attempt(client, SearchMode::Hybrid, params.clone()).await?;
            (
                attempt,
                SearchMode::Hybrid,
                Some(
                    "Guided Search was unavailable; served hybrid raw evidence instead."
                        .to_string(),
                ),
            )
        }
        // Fuzzy + Vector modes are handled by
        // `SearchTool::execute_atlas_{fuzzy,vector}` before this
        // server-routing logic runs. If we ever reach here (e.g. some
        // future caller bypasses the short-circuit), fall back to
        // keyword search with a compatibility note.
        SearchMode::Fuzzy => {
            let attempt =
                execute_api_search_attempt(client, SearchMode::Keyword, params.clone()).await?;
            (
                attempt,
                SearchMode::Keyword,
                Some(
                    "fuzzy search is not available on this deployment, so these are \
                     keyword results."
                        .to_string(),
                ),
            )
        }
        SearchMode::Vector => {
            let attempt =
                execute_api_search_attempt(client, SearchMode::Semantic, params.clone()).await?;
            (
                attempt,
                SearchMode::Semantic,
                Some(
                    "filtered vector search is not available on this deployment, so \
                     these are semantic results."
                        .to_string(),
                ),
            )
        }
    };
    let allow_keyword_broad_fallbacks = allow_broad_fallbacks && !strict_symbol_first_pass;
    let mut quoted_exhaustive_attempted = false;

    // Retry with semantic if hybrid results are low-confidence for NL queries.
    if should_retry_semantic_fallback(original_query, requested_mode, &result) {
        if let Ok(semantic_attempt) =
            execute_api_search_attempt(client, SearchMode::Semantic, params.clone()).await
        {
            if should_prefer_semantic_results(original_query, &result, &semantic_attempt) {
                result = semantic_attempt;
                executed_mode = SearchMode::Semantic;
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    "Hybrid results looked low-confidence for this natural-language query; retried with semantic and used semantic results.",
                );
            }
        }
    }

    // A normalized exact keyword miss needs one complete literal fallback.
    // Exhaustive search already performs index retrieval plus literal live-file
    // coverage, so a separate pattern request only adds another serial round
    // trip without improving the final completeness guarantee.
    if requested_mode == SearchMode::Keyword && !response_has_hits(&result) {
        if let Some(literal) = quoted_keyword_literal.as_ref() {
            quoted_exhaustive_attempted = true;
            let mut exhaustive_params = params.clone();
            exhaustive_params.query = literal.clone();
            if let Ok(exhaustive_attempt) =
                execute_api_search_attempt(client, SearchMode::Exhaustive, exhaustive_params).await
            {
                if response_has_hits(&exhaustive_attempt) {
                    result = exhaustive_attempt;
                    executed_mode = SearchMode::Exhaustive;
                    mode_fallback_note = append_note(
                        mode_fallback_note,
                        "Exact keyword search returned no results; retried exhaustive search for complete literal coverage.",
                    );
                }
            }
        }
    }

    // Refactor/exhaustive can miss while keyword still matches on some indexes.
    // Retry keyword to reduce false-negative zero-result outcomes.
    if matches!(
        requested_mode,
        SearchMode::Refactor | SearchMode::Exhaustive
    ) && !response_has_hits(&result)
        && allow_broad_fallbacks
    {
        if let Ok(keyword_attempt) =
            execute_api_search_attempt(client, SearchMode::Keyword, params.clone()).await
        {
            if response_has_hits(&keyword_attempt) {
                result = keyword_attempt;
                executed_mode = SearchMode::Keyword;
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    "Requested mode returned no results; retried keyword search and found matches.",
                );
            }
        }
    }

    // For keyword misses, progressively retry symbol-aware and semantic-friendly
    // modes to reduce zero-result false negatives.
    if requested_mode == SearchMode::Keyword
        && !response_has_hits(&result)
        && !bounded_identifier_keyword_path
    {
        if should_retry_keyword_with_symbol_modes(&normalized_retry_query) {
            if let Ok(refactor_attempt) =
                execute_api_search_attempt(client, SearchMode::Refactor, params.clone()).await
            {
                if response_has_hits(&refactor_attempt) {
                    result = refactor_attempt;
                    executed_mode = SearchMode::Refactor;
                    mode_fallback_note = append_note(
                        mode_fallback_note,
                        "Keyword search returned no results; retried refactor search for identifier matching.",
                    );
                }
            }

            if !response_has_hits(&result)
                && !quoted_exhaustive_attempted
                && !is_natural_language_phrase_query(original_query)
            {
                if let Ok(exhaustive_attempt) =
                    execute_api_search_attempt(client, SearchMode::Exhaustive, params.clone()).await
                {
                    if response_has_hits(&exhaustive_attempt) {
                        result = exhaustive_attempt;
                        executed_mode = SearchMode::Exhaustive;
                        mode_fallback_note = append_note(
                            mode_fallback_note,
                            "Keyword search returned no results; retried exhaustive search for complete identifier coverage.",
                        );
                    }
                }
            }
        }

        if !response_has_hits(&result)
            && allow_keyword_broad_fallbacks
            && should_retry_keyword_with_semantic(&normalized_retry_query)
        {
            if let Ok(semantic_attempt) =
                execute_api_search_attempt(client, SearchMode::Semantic, params.clone()).await
            {
                if response_has_hits(&semantic_attempt) {
                    result = semantic_attempt;
                    executed_mode = SearchMode::Semantic;
                    mode_fallback_note = append_note(
                        mode_fallback_note,
                        "Keyword search returned no results; retried semantic search for natural-language intent.",
                    );
                }
            }
        }

        if !response_has_hits(&result) && allow_keyword_broad_fallbacks {
            if let Ok(hybrid_attempt) =
                execute_api_search_attempt(client, SearchMode::Hybrid, params.clone()).await
            {
                if response_has_hits(&hybrid_attempt) {
                    result = hybrid_attempt;
                    executed_mode = SearchMode::Hybrid;
                    mode_fallback_note = append_note(
                        mode_fallback_note,
                        "Keyword search returned no results; retried hybrid search as a broad fallback.",
                    );
                }
            }
        }
    }

    if allow_broad_fallbacks && !response_has_hits(&result) {
        if let Some((path_result, path_mode, note)) =
            try_path_aware_fallbacks(client, &params, original_query).await
        {
            result = path_result;
            executed_mode = path_mode;
            mode_fallback_note = append_note(mode_fallback_note, note);
        }
    }

    if let Some(note) = scope_remediation_note(&result) {
        mode_fallback_note = append_note(mode_fallback_note, &note);
    }

    Ok((result, executed_mode, mode_fallback_note))
}

/// Check if team mode should gracefully fall back to hybrid.
fn should_fallback_from_team_error(err: &Error) -> bool {
    match err {
        Error::Http { status, .. } => matches!(status, 400 | 404 | 422),
        Error::Validation(msg) => msg.to_lowercase().contains("team"),
        _ => false,
    }
}

/// Highest score present in a search result set.
fn max_result_score(result: &SearchResponse) -> f64 {
    result
        .results
        .iter()
        .filter_map(|item| item.score)
        .fold(0.0, f64::max)
}

fn response_has_hits(result: &SearchResponse) -> bool {
    !result.results.is_empty() || result.total.unwrap_or(0) > 0
}

fn search_response_structured_value(result: &SearchResponse) -> Value {
    serde_json::to_value(result).unwrap_or_default()
}

fn ensure_search_query_echo(result: &mut SearchResponse, query: &str) {
    // Compact/count API responses may omit the echoed query. The MCP
    // contract must still identify exactly what was executed so agents and
    // fail-closed benchmarks can bind the answer to the request.
    result.query = Some(query.to_string());
}

fn normalize_count_index_trust(result: &mut SearchResponse, output_format: Option<&str>) {
    if !output_format.is_some_and(|format| format.eq_ignore_ascii_case("count"))
        || !result.results.is_empty()
    {
        return;
    }

    // Count responses deliberately omit result rows. A backend `false`
    // coverage verdict in that shape describes the omitted candidate rows,
    // not the rows actually returned to the caller. Keep row-level trust
    // unknown instead of reporting a false incomplete-coverage alarm.
    if let Some(trust) = result.index_trust.as_mut() {
        trust.result_generation_coverage_complete = None;
        trust.result_generation_consistent = None;
    }
    result.result_generation_min = None;
    result.result_generation_max = None;
}

/// The text's line that sends the caller to the API's refactor cursor.
const REFACTOR_CURSOR_NOTE: &str = "[CONTINUATION] More refactor matches are available. Repeat the same mode=\"refactor\" search using the structured `next_cursor` value as `cursor`.";

fn refactor_cursor_continuation_note(result: &SearchResponse) -> Option<&'static str> {
    result.next_cursor.as_ref().map(|_| REFACTOR_CURSOR_NOTE)
}

/// When the structured cut dropped the API's cursor (it would skip the rows
/// the cut left out), the text no longer sends the caller to it: it says
/// where to continue instead.
fn retarget_cursor_note(text: String, structured: &Value) -> String {
    if structured.get("next_cursor").is_some() || !text.contains(REFACTOR_CURSOR_NOTE) {
        return text;
    }
    let instead = match structured.get("next_offset").and_then(Value::as_i64) {
        Some(next) => format!(
            "[CONTINUATION] This page was cut for size: repeat the same mode=\"refactor\" search with offset={next} for the rest (the API's cursor would skip the rows left out)."
        ),
        None => "[CONTINUATION] This page was cut for size: ask again with a smaller limit to page through the rest (the API's cursor would skip the rows left out).".to_string(),
    };
    text.replace(REFACTOR_CURSOR_NOTE, &instead)
}

fn result_symbol_text(item: &mcp_types::api::SearchResult) -> String {
    let mut segments = Vec::new();
    if let Some(path) = item.file_path.as_deref() {
        segments.push(path);
    }
    if let Some(location) = item.location.as_deref() {
        segments.push(location);
    }
    if let Some(breadcrumb) = item.breadcrumb.as_deref() {
        segments.push(breadcrumb);
    }
    if let Some(content) = item.content.as_deref() {
        segments.push(content);
    }
    segments.join(" ").to_lowercase()
}

fn result_matches_symbol_anchors(item: &mcp_types::api::SearchResult, anchors: &[String]) -> bool {
    if anchors.is_empty() {
        return false;
    }
    let haystack = result_symbol_text(item);
    anchors.iter().any(|anchor| haystack.contains(anchor))
}

fn response_has_symbol_anchor_match(result: &SearchResponse, anchors: &[String]) -> bool {
    result
        .results
        .iter()
        .any(|item| result_matches_symbol_anchors(item, anchors))
}

fn local_enrichment_unavailable_warning_for_response(
    query: &str,
    response: &SearchResponse,
    diagnostic: Option<&LocalEnrichDiagnostic>,
    readable_session_folder: Option<&str>,
) -> Option<String> {
    let diagnostic = diagnostic?;
    let normalized_query = normalized_symbol_retry_query(query);
    if !is_identifier_query(&normalized_query) && !looks_like_symbol_anchor_query(query) {
        return None;
    }

    let anchors = extract_symbol_anchor_terms(&normalized_query);
    if anchors.is_empty() || response_has_symbol_anchor_match(response, &anchors) {
        return None;
    }

    // Hosted remote gateway (or headless process): no local filesystem view of
    // the project exists at all, so enrichment can never run and the ingest
    // advice is unactionable — this fired on every identifier-shaped search.
    // The structured scope fields already convey index usability silently.
    let Some(session_folder) = readable_session_folder else {
        tracing::debug!(
            path_chars = diagnostic.folder_path.chars().count(),
            kind = %diagnostic.kind,
            "suppressing LOCAL_ENRICHMENT_UNAVAILABLE: process has no local view of the project"
        );
        return None;
    };

    // If the scan root is missing on this machine (cross-machine index root)
    // the advice must point at the folder that IS readable here — advising an
    // ingest of the missing root re-creates the drift it complains about.
    let refresh_hint_path = if std::path::Path::new(&diagnostic.folder_path).is_dir() {
        diagnostic.folder_path.as_str()
    } else {
        session_folder
    };

    Some(format!(
        "[LOCAL_ENRICHMENT_UNAVAILABLE] Optional local filesystem enrichment could not scan `{}` ({}: {}); hosted indexed results are still usable. {}",
        diagnostic.folder_path,
        diagnostic.kind,
        diagnostic.detail,
        exact_checkout_refresh_instruction(refresh_hint_path)
    ))
}

/// Whether hybrid results for this query should be retried semantically.
fn adaptive_hybrid_retry_threshold(query: &str) -> f64 {
    if looks_like_symbol_anchor_query(query) || is_identifier_query(query) {
        return 0.4;
    }
    if contains_code_identifiers(query) {
        return 0.48;
    }
    if QUESTION_WORDS
        .iter()
        .any(|word| query.trim_start().to_ascii_lowercase().starts_with(word))
    {
        return 0.6;
    }
    HYBRID_LOW_CONFIDENCE_SCORE
}

fn adaptive_semantic_switch_improvement(query: &str) -> f64 {
    if contains_code_identifiers(query) || looks_like_symbol_anchor_query(query) {
        0.04
    } else {
        SEMANTIC_SWITCH_MIN_IMPROVEMENT
    }
}

fn should_retry_semantic_fallback(query: &str, mode: SearchMode, result: &SearchResponse) -> bool {
    if mode != SearchMode::Hybrid {
        return false;
    }

    // Only retry for queries that have a natural-language component.
    // The old check `recommend_search_mode == Semantic` was too strict —
    // it excluded NL queries that happened to contain UI component terms
    // like "page", "layout", "route" (which route to Hybrid, not Semantic).
    // Instead, skip retry only for clearly structural/symbol queries.
    let recommended = recommend_search_mode(query, None).0;
    let is_structural = matches!(
        recommended,
        SearchMode::Pattern | SearchMode::Exhaustive | SearchMode::Refactor | SearchMode::Team
    );
    if is_structural {
        return false;
    }
    // Skip for single-token identifier queries — these are keyword territory.
    if is_identifier_query(query) || looks_like_symbol_anchor_query(query) {
        return false;
    }

    let has_hits = !result.results.is_empty() || result.total.unwrap_or(0) > 0;
    if !has_hits {
        return true;
    }

    // Count-only responses can legitimately have hits with no result rows.
    if result.results.is_empty() {
        return false;
    }

    // A question that hybrid answered is answered: a second request to the
    // API for the same question, made because the top score looked low, cost
    // a round trip and replaced the API's ranking with a guess about scores.
    if asks_by_meaning(query) {
        return false;
    }

    max_result_score(result) < adaptive_hybrid_retry_threshold(query)
}

/// Whether semantic results are strong enough to replace hybrid output.
fn should_prefer_semantic_results(
    query: &str,
    hybrid_result: &SearchResponse,
    semantic_result: &SearchResponse,
) -> bool {
    if semantic_result.results.is_empty() {
        return false;
    }
    if hybrid_result.results.is_empty() {
        return true;
    }

    let hybrid_top = max_result_score(hybrid_result);
    let semantic_top = max_result_score(semantic_result);
    semantic_top > hybrid_top + adaptive_semantic_switch_improvement(query)
}

/// Whether keyword mode should retry semantic search on zero results: for a
/// question routed by meaning, and for a callers question routed to keyword,
/// whose name may be in no line (the question is asked by meaning then; cold
/// review of the keyword route, R-S1).
fn should_retry_keyword_with_semantic(query: &str) -> bool {
    matches!(
        recommend_search_mode(query, None).0,
        SearchMode::Semantic | SearchMode::Hybrid
    ) || crate::domains::search_structure::callers_keyword_name(query).is_some()
}

/// Whether keyword mode should retry symbol-oriented modes on zero results.
fn should_retry_keyword_with_symbol_modes(query: &str) -> bool {
    is_identifier_query(query) || looks_like_symbol_anchor_query(query)
}

/// Send the file at `target_path` of the checkout at `path_for_log` again,
/// in the background, once its binding to the project and workspace is
/// checked again.
///
/// The repair reads git and waits for local index state another process may
/// hold (up to 10 s), and such a wait blocks the thread it runs on. It runs
/// on a blocking thread, so the server's async workers stay free for the
/// other tool calls.
fn spawn_targeted_reingest(
    client: ContextStreamClient,
    project_id: Uuid,
    bound_workspace_id: Uuid,
    path_for_log: String,
    target_path: String,
) {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(async move {
            let Some(_) = validated_checkout_content_workspace(
                &client,
                &path_for_log,
                Some(bound_workspace_id),
                project_id,
                "targeted_reingest",
            )
            .await
            else {
                return;
            };
            let (files, deleted_paths) =
                match ContextStreamClient::targeted_text_file_decision(&path_for_log, &target_path) {
                    TargetedFileDecision::Upload(payload) => (vec![payload], Vec::new()),
                    TargetedFileDecision::Delete(path) => (Vec::new(), vec![path]),
                    TargetedFileDecision::Reject => return,
                };
            if mcp_session::auto_init::checkout_binding_workspace(&path_for_log, project_id)
                != Some(bound_workspace_id)
            {
                tracing::warn!(
                    path_chars = path_for_log.chars().count(),
                    project_id = %project_id,
                    "targeted search repair skipped because checkout identity changed while reading the payload"
                );
                return;
            }
            match client
                .ingest_files_from_hook(
                    project_id,
                    bound_workspace_id,
                    files,
                    deleted_paths,
                    true,
                    Some("targeted_reingest"),
                    Some(&path_for_log),
                    false,
                    false,
                )
                .await
            {
                Ok(result) => {
                    let files = result.files_indexed;
                    tracing::debug!(
                        "targeted re-index completed: {} files indexed from {}",
                        files,
                        path_for_log
                    );
                }
                Err(err) => {
                    tracing::debug!("targeted re-index failed for {}: {}", path_for_log, err);
                }
            }
        })
    });
}

fn maybe_trigger_targeted_reingest(
    client: &ContextStreamClient,
    workspace_id: Option<Uuid>,
    resolved_project_id: Option<Uuid>,
    checkout_root: Option<&str>,
    local_probe: Option<&LocalPathProbe>,
    index_health: Option<&IndexHealth>,
) -> Option<String> {
    let local_probe = local_probe?;
    let index_health = index_health?;
    if !index_health.should_refresh() {
        return None;
    }
    let project_id = resolved_project_id?;
    let checkout_root = checkout_root?;
    let bound_workspace_id =
        mcp_session::auto_init::checkout_binding_workspace(checkout_root, project_id)?;
    if workspace_id.is_some_and(|hinted| hinted != bound_workspace_id) {
        return None;
    }
    match ContextStreamClient::targeted_text_file_decision(
        checkout_root,
        &local_probe.absolute_path,
    ) {
        TargetedFileDecision::Upload(_) | TargetedFileDecision::Delete(_) => {}
        TargetedFileDecision::Reject => return None,
    }

    spawn_targeted_reingest(
        client.clone(),
        project_id,
        bound_workspace_id,
        checkout_root.to_string(),
        local_probe.absolute_path.clone(),
    );

    Some(format!(
        "Detected index drift for local path `{}`; scheduled a checkout-validated exact-path repair on `{}`. Retry this search shortly.",
        local_probe.display_path,
        checkout_root
    ))
}

/// Parse `branch:`, `lang:`, `language:`, `path:`, `recent:Nd`,
/// `project:<uuid>`, and `decision:<uuid>` tokens out of a vector
/// search query. Returns the residual query (with parsed tokens
/// stripped), the filled-in [`AtlasVectorFilter`], and an
/// optionally-parsed project UUID that overrides the caller-supplied
/// scope when both are present.
fn parse_vector_filters(
    query: &str,
) -> (
    String,
    mcp_types::atlas_layer::AtlasVectorFilter,
    Option<Uuid>,
) {
    use mcp_types::atlas_layer::AtlasVectorFilter;
    let mut filter = AtlasVectorFilter::default();
    let mut project_id: Option<Uuid> = None;
    let mut residual: Vec<&str> = Vec::new();

    for token in query.split_whitespace() {
        let Some((key, value)) = token.split_once(':') else {
            residual.push(token);
            continue;
        };
        let value_trim = value.trim_matches(|c: char| c == '\'' || c == '"');
        match key.to_ascii_lowercase().as_str() {
            "branch" if !value_trim.is_empty() => {
                filter.branch = Some(value_trim.to_string());
            }
            "lang" | "language" if !value_trim.is_empty() => {
                filter.language = Some(value_trim.to_ascii_lowercase());
            }
            "path" if !value_trim.is_empty() => {
                filter.path_prefix = Some(value_trim.to_string());
            }
            "recent" if !value_trim.is_empty() => {
                if let Some(d) = parse_recent_duration(value_trim) {
                    filter.updated_after = Some(chrono::Utc::now() - d);
                } else {
                    residual.push(token);
                }
            }
            "project" if !value_trim.is_empty() => {
                if let Ok(pid) = Uuid::parse_str(value_trim) {
                    project_id = Some(pid);
                } else {
                    residual.push(token);
                }
            }
            "decision" if !value_trim.is_empty() => {
                if let Ok(did) = Uuid::parse_str(value_trim) {
                    filter.decision_id = Some(did);
                } else {
                    residual.push(token);
                }
            }
            _ => residual.push(token),
        }
    }

    (residual.join(" "), filter, project_id)
}

/// Parse `7d`, `4h`, `30m` → [`chrono::Duration`]. Returns `None` on
/// anything else (`garbage`, `1y` — intentionally not supported).
fn parse_recent_duration(raw: &str) -> Option<chrono::Duration> {
    let raw = raw.trim();
    let (num_str, unit) = raw.split_at(raw.len().saturating_sub(1));
    let n: i64 = num_str.parse().ok()?;
    match unit {
        "d" | "D" => Some(chrono::Duration::days(n)),
        "h" | "H" => Some(chrono::Duration::hours(n)),
        "m" | "M" => Some(chrono::Duration::minutes(n)),
        _ => None,
    }
}

/// Render a human-friendly summary of an [`AtlasVectorFilter`].
fn summarize_filter(scope: &mcp_types::atlas_layer::AtlasVectorScope) -> String {
    let f = &scope.filter;
    let mut parts = Vec::new();
    if let Some(pid) = scope.project_id {
        parts.push(format!("project={}", pid));
    }
    if let Some(b) = &f.branch {
        parts.push(format!("branch={}", b));
    }
    if let Some(l) = &f.language {
        parts.push(format!("lang={}", l));
    }
    if let Some(p) = &f.path_prefix {
        parts.push(format!("path={}*", p));
    }
    if let Some(ua) = f.updated_after {
        parts.push(format!("updated>={}", ua.to_rfc3339()));
    }
    if let Some(d) = f.decision_id {
        parts.push(format!("decision={}", d));
    }
    if parts.is_empty() {
        "<none>".to_string()
    } else {
        format!("{{{}}}", parts.join(", "))
    }
}

/// Input for the unified search tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchInput {
    pub query: String,
    pub mode: Option<String>,
    /// Optional tokenizer encoding used only for whole-wire budget accounting.
    /// `encoding` is accepted as a compatibility alias.
    #[serde(default, alias = "encoding", skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
    /// The task behind a guided search. This lets the Navigator explain where
    /// to work rather than merely restating the literal query.
    pub intent: Option<String>,
    pub workspace_id: Option<String>,
    pub project_id: Option<String>,
    pub limit: Option<i64>,
    pub file_types: Option<Vec<String>>,
    pub include_content: Option<bool>,
    pub include_memory: Option<bool>,
    pub include_vcs: Option<bool>,
    pub output_format: Option<String>,
    /// `true` returns the complete answer with every diagnostic, as every
    /// answer was before the compact default.
    #[serde(default)]
    pub explain: Option<bool>,
    pub context_lines: Option<i64>,
    pub content_max_chars: Option<i64>,
    pub exact_match_boost: Option<f64>,
    pub offset: Option<i64>,
    /// Opaque keyset continuation returned by a prior refactor search. Pass
    /// back unchanged with the same query and scope.
    pub cursor: Option<String>,
    /// Pre-computed query embedding for `mode="vector"` calls. The
    /// remote binary does not yet run an embedder locally; callers
    /// supply the vector. Length must match the Atlas Vector index
    /// (match the dimension configured for the project search index).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_vector: Option<Vec<f32>>,
}

fn normalize_search_tokenizer_hint(value: Option<&str>) -> Result<Option<String>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if value.chars().count() > 64 {
        return Err(Error::Validation(
            "tokenizer must be at most 64 characters".to_string(),
        ));
    }
    Ok(Some(value.to_ascii_lowercase()))
}

fn resolve_search_tokenizer(explicit: Option<&str>, cached_model: Option<&str>) -> Option<String> {
    explicit.map(str::to_string).or_else(|| {
        cached_model
            .and_then(mcp_model_registry::tokenizer_encoding)
            .map(str::to_string)
    })
}

#[derive(Debug, Serialize)]
struct GuidedSearchApiRequest<'a> {
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    intent: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    installation_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checkout_locator: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grounding_handle: Option<&'a str>,
    limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GuidedSearchTarget {
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lines: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(default)]
    why: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GuidedSearchGuidance {
    #[serde(default)]
    answer: String,
    #[serde(default)]
    targets: Vec<GuidedSearchTarget>,
    #[serde(default)]
    confidence: f32,
    #[serde(default)]
    followup_queries: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GuidedSearchRawResult {
    #[serde(default)]
    file_path: String,
    #[serde(default)]
    start_line: i64,
    #[serde(default)]
    end_line: i64,
    #[serde(default)]
    language: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    source_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GuidedSearchApiResponse {
    #[serde(default)]
    query: String,
    #[serde(default)]
    workspace_id: Option<Uuid>,
    #[serde(default)]
    project_id: Option<Uuid>,
    #[serde(default)]
    checkout_scope: Option<CheckoutScopeStatus>,
    #[serde(default)]
    guidance: Option<GuidedSearchGuidance>,
    #[serde(default)]
    degraded: bool,
    /// Stable, bounded API outcome code (for example `navigator_timeout` or
    /// `validation_rejected`). Older API deployments omit it.
    #[serde(default)]
    degradation_reason: Option<String>,
    /// Parse/validation failures may be repaired deterministically from the
    /// verified raw evidence. Preserve that bounded operator signal while the
    /// final response remains healthy and immediately actionable.
    #[serde(default)]
    guidance_recovery_reason: Option<String>,
    #[serde(default)]
    guidance_latency_ms: i64,
    #[serde(default)]
    retrieval_latency_ms: i64,
    #[serde(default)]
    navigator_latency_ms: i64,
    /// True API handler-entry-to-response-ready latency. Newer API
    /// deployments provide this in addition to the backward-compatible
    /// retrieval-plus-Navigator `guidance_latency_ms` field.
    #[serde(default)]
    total_latency_ms: Option<i64>,
    #[serde(default)]
    code_evidence_count: Option<usize>,
    #[serde(default)]
    memory_evidence_count: Option<usize>,
    #[serde(default)]
    grounding_handle: Option<String>,
    #[serde(default)]
    grounding_base_reused: bool,
    #[serde(default)]
    results: Vec<GuidedSearchRawResult>,
    #[serde(default)]
    knowledge: Vec<String>,
}

fn guided_search_limit(input: &SearchInput) -> usize {
    input
        .limit
        .unwrap_or(GUIDED_SEARCH_DEFAULT_LIMIT as i64)
        .clamp(1, GUIDED_SEARCH_MAX_LIMIT as i64) as usize
}

fn guided_degradation_message(reason: Option<&str>) -> &'static str {
    match reason {
        Some("zero_evidence") => {
            "No grounded evidence was available for Navigator synthesis; use the raw fallback evidence below."
        }
        Some("navigator_timeout") | Some("end_to_end_timeout") => {
            "Navigator synthesis exceeded its bounded latency budget; the raw evidence remains usable."
        }
        Some("provider_error") => {
            "Navigator synthesis encountered a model-provider error; the raw evidence remains usable."
        }
        Some("parse_error") => {
            "Navigator returned an unusable structured response; the raw evidence remains usable."
        }
        Some("validation_rejected") => {
            "Navigator guidance did not satisfy the evidence contract; the raw evidence remains usable."
        }
        Some("code_retrieval_timeout") => {
            "Code retrieval exceeded its bounded latency budget; any raw evidence returned remains usable."
        }
        Some("code_retrieval_error") => {
            "Code retrieval encountered a bounded backend error; any raw evidence returned remains usable."
        }
        Some("transport_fallback") => {
            "Guided Search transport was unavailable; bounded hybrid raw evidence was served instead."
        }
        Some("api_unspecified") | Some("api_unknown") => {
            "Guided Search returned a degraded response without a recognized machine reason; the raw evidence remains usable."
        }
        _ => "Navigator synthesis was unavailable; the raw evidence remains usable.",
    }
}

/// Normalize API-provided degradation codes before they reach structured
/// output or metric labels. Mixed-version deployments may omit the field;
/// unknown/human prose must never become an unbounded protocol value.
fn stable_guided_degradation_reason(reason: Option<&str>) -> &'static str {
    match reason.map(str::trim) {
        Some("zero_evidence") => "zero_evidence",
        Some("navigator_timeout") => "navigator_timeout",
        Some("end_to_end_timeout") => "end_to_end_timeout",
        Some("provider_error") => "provider_error",
        Some("parse_error") => "parse_error",
        Some("validation_rejected") => "validation_rejected",
        Some("code_retrieval_timeout") => "code_retrieval_timeout",
        Some("code_retrieval_error") => "code_retrieval_error",
        Some("transport_fallback") => "transport_fallback",
        Some("") | None => "api_unspecified",
        Some(_) => "api_unknown",
    }
}

fn guided_degradation_metric_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("zero_evidence") => "zero_evidence",
        Some("navigator_timeout") => "navigator_timeout",
        Some("end_to_end_timeout") => "end_to_end_timeout",
        Some("provider_error") => "provider_error",
        Some("parse_error") => "parse_error",
        Some("validation_rejected") => "validation_rejected",
        Some("code_retrieval_timeout") => "code_retrieval_timeout",
        Some("code_retrieval_error") => "code_retrieval_error",
        Some("transport_fallback") => "transport_fallback",
        Some("api_unspecified") => "api_unspecified",
        Some("api_unknown") => "api_unknown",
        Some(_) => "api_unknown",
        None => "api_unspecified",
    }
}

fn stable_guided_recovery_reason(reason: Option<&str>) -> Option<&'static str> {
    match reason.map(str::trim) {
        Some("parse_error") => Some("parse_error"),
        Some("validation_rejected") => Some("validation_rejected"),
        Some("provider_error") => Some("provider_error"),
        Some("navigator_timeout") => Some("navigator_timeout"),
        Some("") | None => None,
        Some(_) => Some("api_unknown"),
    }
}

fn guided_primary_budget(total: Duration) -> Duration {
    let proportional_reserve = total / 5;
    let reserve = proportional_reserve.min(GUIDED_SEARCH_FALLBACK_RESERVE_MAX);
    total.saturating_sub(reserve)
}

fn guided_finalization_reserve(total: Duration) -> Duration {
    (total / 20).min(GUIDED_SEARCH_FINALIZATION_RESERVE_MAX)
}

/// One absolute wall-clock owned by the public `search` handler. The primary
/// Guided request may consume at most 80% (capped so hybrid retains <=1s), and
/// hybrid must stop before the small finalization reserve. No phase is allowed
/// to reset either deadline after handler prework has already elapsed.
///
/// It reads the runtime's clock (`tokio::time`), the clock its timeouts wait
/// on. That is the system clock, except in a test that stops the runtime's
/// clock to make these deadlines pass exactly when it says.
#[derive(Debug, Clone, Copy)]
struct GuidedExecutionBudget {
    started: tokio::time::Instant,
    primary_deadline: tokio::time::Instant,
    fallback_deadline: tokio::time::Instant,
    deadline: tokio::time::Instant,
    total: Duration,
    #[cfg(test)]
    prework_delay: Duration,
    #[cfg(test)]
    finalization_delay: Duration,
}

impl GuidedExecutionBudget {
    fn new(started: tokio::time::Instant, total: Duration) -> Self {
        let primary_deadline = started + guided_primary_budget(total);
        let deadline = started + total;
        let fallback_deadline = deadline
            .checked_sub(guided_finalization_reserve(total))
            .unwrap_or(primary_deadline)
            .max(primary_deadline);
        Self {
            started,
            primary_deadline,
            fallback_deadline,
            deadline,
            total,
            #[cfg(test)]
            prework_delay: Duration::ZERO,
            #[cfg(test)]
            finalization_delay: Duration::ZERO,
        }
    }

    /// A budget whose primary share is `primary` rather than its usual 80%,
    /// so a test can make the guided request time out while the fallback keeps
    /// a window no busy host can miss: a 25 ms budget left hybrid about 4 ms,
    /// and on the 24-core lane host its request sometimes never left
    /// (2026-11-02).
    #[cfg(test)]
    fn with_primary(started: tokio::time::Instant, primary: Duration, total: Duration) -> Self {
        let mut budget = Self::new(started, total);
        budget.primary_deadline = started + primary.min(total);
        budget.fallback_deadline = budget.fallback_deadline.max(budget.primary_deadline);
        budget
    }

    #[cfg(test)]
    fn with_test_delays(mut self, prework: Duration, finalization: Duration) -> Self {
        self.prework_delay = prework;
        self.finalization_delay = finalization;
        self
    }

    fn primary_remaining(self) -> Duration {
        self.primary_deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    fn fallback_remaining(self) -> Duration {
        self.fallback_deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    fn remaining(self) -> Duration {
        self.deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    fn elapsed_ms(self) -> i64 {
        self.started.elapsed().as_millis().min(i64::MAX as u128) as i64
    }
}

fn guided_output_format(input: &SearchInput) -> &str {
    input.output_format.as_deref().unwrap_or_else(|| {
        if input.include_content == Some(false) {
            "minimal"
        } else {
            "full"
        }
    })
}

fn guided_result_location(result: &GuidedSearchRawResult) -> String {
    match (result.start_line, result.end_line) {
        (start, end) if start > 0 && end > start => {
            format!("{}:{}-{}", result.file_path, start, end)
        }
        (start, _) if start > 0 => format!("{}:{}", result.file_path, start),
        _ => result.file_path.clone(),
    }
}

fn format_guided_evidence_line(
    index: usize,
    result: &GuidedSearchRawResult,
    show_content: bool,
) -> String {
    let language = if result.language.trim().is_empty() {
        String::new()
    } else {
        format!(" [{}]", result.language.trim())
    };
    let mut line = format!(
        "{}. {}{}\n",
        index,
        guided_result_location(result),
        language
    );
    if show_content {
        let preview: String = result.snippet.trim().chars().take(300).collect();
        if !preview.is_empty() {
            let preview = preview.lines().take(4).collect::<Vec<_>>().join("\n");
            line.push_str("   ");
            line.push_str(&preview.replace('\n', "\n   "));
            line.push('\n');
        }
    }
    line
}

/// Preserve the ordinary guided response shape when it is already small. For
/// oversized model prose/snippets, build a bounded equivalent directly instead
/// of first cloning multi-megabyte strings into a second JSON tree only to shed
/// them immediately afterward.
fn guided_search_structured_value(response: &GuidedSearchApiResponse) -> Value {
    let structured_budget = search_structured_output_budget();
    if serialized_size_up_to(response, structured_budget).bytes <= structured_budget {
        return serde_json::to_value(response).unwrap_or_else(|_| serde_json::json!({}));
    }

    let guidance = response.guidance.as_ref().map(|guidance| {
        let targets = guidance
            .targets
            .iter()
            .take(4)
            .map(|target| {
                serde_json::json!({
                    "path": truncate_json_string(&target.path, 512),
                    "lines": target.lines.as_deref().map(|value| truncate_json_string(value, 128)),
                    "symbol": target.symbol.as_deref().map(|value| truncate_json_string(value, 128)),
                    "why": truncate_json_string(&target.why, 512),
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "answer": truncate_json_string(&guidance.answer, 4_000),
            "targets": targets,
            "confidence": guidance.confidence,
            "followup_queries": guidance
                .followup_queries
                .iter()
                .take(2)
                .map(|query| truncate_json_string(query, 512))
                .collect::<Vec<_>>(),
        })
    });
    let results = response
        .results
        .iter()
        .take(GUIDED_SEARCH_MAX_LIMIT)
        .map(|result| {
            serde_json::json!({
                "file_path": truncate_json_string(&result.file_path, 512),
                "start_line": result.start_line,
                "end_line": result.end_line,
                "language": truncate_json_string(&result.language, 64),
                "snippet": truncate_json_string(&result.snippet, 700),
                "source_type": truncate_json_string(&result.source_type, 64),
            })
        })
        .collect::<Vec<_>>();

    serde_json::json!({
        "query": truncate_json_string(&response.query, 512),
        "workspace_id": response.workspace_id,
        "project_id": response.project_id,
        "checkout_scope": response.checkout_scope,
        "guidance": guidance,
        "degraded": response.degraded,
        "degradation_reason": response.degradation_reason,
        "guidance_recovery_reason": response.guidance_recovery_reason,
        "guidance_latency_ms": response.guidance_latency_ms,
        "retrieval_latency_ms": response.retrieval_latency_ms,
        "navigator_latency_ms": response.navigator_latency_ms,
        "total_latency_ms": response.total_latency_ms,
        "code_evidence_count": response.code_evidence_count,
        "memory_evidence_count": response.memory_evidence_count,
        "grounding_handle": response
            .grounding_handle
            .as_deref()
            .map(|handle| truncate_json_string(handle, 1_024)),
        "grounding_base_reused": response.grounding_base_reused,
        "results": results,
        "knowledge": response
            .knowledge
            .iter()
            .take(10)
            .map(|item| truncate_json_string(item, 600))
            .collect::<Vec<_>>(),
        "guided_precompacted": true,
    })
}

/// Render raw, directly-actionable evidence before the optional Navigator
/// synthesis. This ordering is deliberate: agents can start reading/editing
/// even when guidance is degraded, slow, or absent.
fn render_guided_search_response(
    response: &GuidedSearchApiResponse,
    intent: Option<&str>,
    output_format: Option<&str>,
    degradation_message: Option<&str>,
) -> (String, Value) {
    let degradation_message = degradation_message.or_else(|| {
        response
            .degraded
            .then(|| guided_degradation_message(response.degradation_reason.as_deref()))
    });
    let format = output_format.unwrap_or("full").to_ascii_lowercase();
    let rendered_query = truncate_json_string(response.query.trim(), 512);
    let mut text = format!(
        "[GUIDED_EVIDENCE] {} raw result(s) for `{}`.\n",
        response.results.len(),
        rendered_query
    );

    if format != "count" {
        let show_content = format == "full";
        let output_budget = search_text_output_budget();
        let mut rendered = 0usize;
        let mut seen_paths = HashSet::new();
        for result in &response.results {
            let line = if format == "paths" {
                let location = guided_result_location(result);
                if !seen_paths.insert(location.clone()) {
                    continue;
                }
                format!("{}\n", location)
            } else {
                format_guided_evidence_line(rendered + 1, result, show_content)
            };
            if text.len() + line.len() > output_budget {
                break;
            }
            text.push_str(&line);
            rendered += 1;
        }
        if rendered < response.results.len() {
            text.push_str(&format!(
                "… +{} raw result(s) omitted to stay within the output budget.\n",
                response.results.len() - rendered
            ));
        }

        if response.degraded || degradation_message.is_some() {
            text.push_str("\n[GUIDED_DEGRADED] ");
            text.push_str(degradation_message.unwrap_or(
                "Navigator synthesis was unavailable; the raw evidence above remains usable.",
            ));
            text.push('\n');
        } else if let Some(guidance) = response.guidance.as_ref() {
            text.push_str(&format!(
                "\n[GUIDANCE] confidence={}%.\n",
                (guidance.confidence.clamp(0.0, 1.0) * 100.0).round() as i64
            ));
            if !guidance.answer.trim().is_empty() {
                text.push_str(&truncate_json_string(guidance.answer.trim(), 4_000));
                text.push('\n');
            }
            for target in guidance.targets.iter().take(4) {
                let lines = target
                    .lines
                    .as_deref()
                    .filter(|lines| !lines.trim().is_empty())
                    .map(|lines| format!(":{}", truncate_json_string(lines.trim(), 128)))
                    .unwrap_or_default();
                let symbol = target
                    .symbol
                    .as_deref()
                    .filter(|symbol| !symbol.trim().is_empty())
                    .map(|symbol| format!(" `{}`", truncate_json_string(symbol.trim(), 128)))
                    .unwrap_or_default();
                let why = if target.why.trim().is_empty() {
                    String::new()
                } else {
                    format!(" — {}", truncate_json_string(target.why.trim(), 512))
                };
                text.push_str(&format!(
                    "- `{}{}`{}{}\n",
                    truncate_json_string(&target.path, 512),
                    lines,
                    symbol,
                    why
                ));
            }
            if !guidance.followup_queries.is_empty() {
                text.push_str(&format!(
                    "Follow-up if needed: {}\n",
                    guidance
                        .followup_queries
                        .iter()
                        .take(2)
                        .map(|query| format!("`{}`", truncate_json_string(query, 512)))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }

    let mut structured = guided_search_structured_value(response);
    if let Some(object) = structured.as_object_mut() {
        object.insert("mode".to_string(), Value::String("guided".to_string()));
        object.insert("raw_evidence_first".to_string(), Value::Bool(true));
        object.insert(
            "result_count".to_string(),
            serde_json::json!(response.results.len()),
        );
        match format.as_str() {
            "count" => {
                object.insert("results".to_string(), Value::Array(Vec::new()));
                object.remove("guidance");
                object.remove("knowledge");
            }
            "paths" => {
                let mut seen = HashSet::new();
                let paths = response
                    .results
                    .iter()
                    .filter_map(|result| {
                        let path = truncate_json_string(&guided_result_location(result), 512);
                        seen.insert(path.clone())
                            .then(|| serde_json::json!({ "path": path }))
                    })
                    .collect();
                object.insert("results".to_string(), Value::Array(paths));
                object.remove("guidance");
                object.remove("knowledge");
            }
            "minimal" => {
                let results = response
                    .results
                    .iter()
                    .map(|result| {
                        serde_json::json!({
                            "file_path": truncate_json_string(&result.file_path, 512),
                            "start_line": result.start_line,
                            "end_line": result.end_line,
                            "language": truncate_json_string(&result.language, 64),
                            "source_type": truncate_json_string(&result.source_type, 64),
                        })
                    })
                    .collect();
                object.insert("results".to_string(), Value::Array(results));
            }
            _ => {}
        }
        if let Some(intent) = intent {
            object.insert("intent".to_string(), Value::String(intent.to_string()));
        }
        if let Some(message) = degradation_message {
            object.insert(
                "degradation_message".to_string(),
                Value::String(message.to_string()),
            );
            if response.degraded {
                object.insert(
                    "degradation_reason".to_string(),
                    Value::String(
                        stable_guided_degradation_reason(response.degradation_reason.as_deref())
                            .to_string(),
                    ),
                );
            }
        }
    }
    (text, structured)
}

fn guided_response_from_search_response(
    query: &str,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    response: SearchResponse,
) -> GuidedSearchApiResponse {
    let retrieval_latency_ms = response.query_time_ms.unwrap_or_default();
    let checkout_scope = response.checkout_scope.clone();
    let results: Vec<GuidedSearchRawResult> = response
        .results
        .into_iter()
        .filter_map(|result| {
            let metadata = result.metadata.as_ref();
            let file_path = result
                .file_path
                .or(result.location)
                .or(result.breadcrumb)
                .filter(|path| !path.trim().is_empty())?;
            let start_line = result
                .start_line
                .or_else(|| {
                    metadata
                        .and_then(|value| value.get("start_line"))
                        .and_then(Value::as_i64)
                })
                .unwrap_or_default();
            let end_line = metadata
                .and_then(|value| value.get("end_line"))
                .and_then(Value::as_i64)
                .unwrap_or(start_line);
            let snippet = result
                .content
                .or_else(|| {
                    metadata
                        .and_then(|value| value.get("snippet"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            Some(GuidedSearchRawResult {
                file_path,
                start_line,
                end_line,
                language: result.language.unwrap_or_default(),
                snippet,
                source_type: result
                    .origin
                    .unwrap_or_else(|| "hybrid_fallback".to_string()),
            })
        })
        .collect();

    GuidedSearchApiResponse {
        query: query.to_string(),
        workspace_id,
        project_id,
        checkout_scope,
        guidance: None,
        degraded: true,
        degradation_reason: Some("transport_fallback".to_string()),
        guidance_recovery_reason: None,
        guidance_latency_ms: retrieval_latency_ms,
        retrieval_latency_ms,
        navigator_latency_ms: 0,
        total_latency_ms: Some(retrieval_latency_ms),
        code_evidence_count: Some(results.len()),
        memory_evidence_count: Some(0),
        grounding_handle: None,
        grounding_base_reused: false,
        results,
        knowledge: Vec::new(),
    }
}

fn guided_deadline_exhausted_result(
    input: &SearchInput,
    workspace_id: Option<Uuid>,
    project_id: Option<Uuid>,
    budget: GuidedExecutionBudget,
) -> ToolResult {
    let response = GuidedSearchApiResponse {
        query: input.query.clone(),
        workspace_id,
        project_id,
        checkout_scope: None,
        guidance: None,
        degraded: true,
        degradation_reason: Some("end_to_end_timeout".to_string()),
        guidance_recovery_reason: None,
        guidance_latency_ms: 0,
        retrieval_latency_ms: 0,
        navigator_latency_ms: 0,
        total_latency_ms: Some(budget.elapsed_ms().max(budget.total.as_millis() as i64)),
        code_evidence_count: Some(0),
        memory_evidence_count: Some(0),
        grounding_handle: None,
        grounding_base_reused: false,
        results: Vec::new(),
        knowledge: Vec::new(),
    };
    let (text, structured) = render_guided_search_response(
        &response,
        input.intent.as_deref(),
        Some(guided_output_format(input)),
        Some(guided_degradation_message(Some("end_to_end_timeout"))),
    );
    bounded_search_tool_result(text, structured)
}

fn record_guided_total_latency(result: &ToolResult, budget: GuidedExecutionBudget) {
    let elapsed_ms = result
        .structured_content
        .as_ref()
        .and_then(|value| value.get("total_latency_ms"))
        .and_then(Value::as_i64)
        .unwrap_or_else(|| budget.elapsed_ms())
        .max(0);
    metrics::histogram!("mcp_guided_search_total_latency_ms").record(elapsed_ms as f64);
}

async fn finalize_guided_search_result(
    result: ToolResult,
    timeout_result: ToolResult,
    policy: SearchWireTokenizerPolicy,
    budget: GuidedExecutionBudget,
) -> ToolResult {
    #[cfg(test)]
    if !budget.finalization_delay.is_zero() {
        tokio::time::sleep(budget.finalization_delay).await;
    }

    let remaining = budget.remaining();
    if remaining.is_zero() {
        return apply_search_wire_tokenizer_with_budget(timeout_result, &policy, Some(budget));
    }

    let worker_policy = policy.clone();
    let worker = tokio::task::spawn_blocking(move || {
        apply_search_wire_tokenizer_with_budget(result, &worker_policy, Some(budget))
    });
    match tokio::time::timeout(remaining, worker).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "guided search finalization worker failed");
            apply_search_wire_tokenizer_with_budget(timeout_result, &policy, Some(budget))
        }
        Err(_) => {
            tracing::warn!(
                timeout_ms = budget.total.as_millis() as u64,
                "guided search finalization exhausted the single handler deadline"
            );
            apply_search_wire_tokenizer_with_budget(timeout_result, &policy, Some(budget))
        }
    }
}

/// Unified search tool handler.
pub struct SearchTool {
    client: ContextStreamClient,
    server_auto_route: bool,
    session: Arc<SessionManager>,
    index_keeper: Arc<super::index_keeper::IndexKeeper>,
    /// Atlas product layer for premium MongoDB Atlas-backed search
    /// modes (currently `fuzzy` via Atlas Search). No-op for the local
    /// stdio binary; populated by `register_search_tools` from the
    /// registry on the remote build.
    atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    #[cfg(test)]
    guided_test_prework_delay: Duration,
    #[cfg(test)]
    guided_test_finalization_delay: Duration,
}

impl SearchTool {
    pub fn new(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        index_keeper: Arc<super::index_keeper::IndexKeeper>,
        atlas_layer: mcp_types::atlas_layer::AtlasLayer,
    ) -> Self {
        static SERVER_AUTO_ROUTE: OnceLock<bool> = OnceLock::new();
        let server_auto_route = *SERVER_AUTO_ROUTE.get_or_init(|| {
            !std::env::var("CONTEXTSTREAM_SEARCH_AUTO_ROUTE")
                .is_ok_and(|route| route.trim().eq_ignore_ascii_case("client"))
        });
        Self {
            client,
            server_auto_route,
            session,
            index_keeper,
            atlas_layer,
            #[cfg(test)]
            guided_test_prework_delay: Duration::ZERO,
            #[cfg(test)]
            guided_test_finalization_delay: Duration::ZERO,
        }
    }

    #[cfg(test)]
    fn with_guided_test_delays(mut self, prework: Duration, finalization: Duration) -> Self {
        self.guided_test_prework_delay = prework;
        self.guided_test_finalization_delay = finalization;
        self
    }

    #[cfg(test)]
    async fn execute_guided_search(
        &self,
        input: &SearchInput,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        resolved_grounding_handle: Option<String>,
        checkout_scope: Option<CheckoutRoutingScope>,
        use_search_cache: bool,
        cache_key: String,
    ) -> Result<ToolResult> {
        self.execute_guided_search_with_timeout(
            input,
            workspace_id,
            project_id,
            resolved_grounding_handle,
            checkout_scope,
            use_search_cache,
            cache_key,
            GUIDED_SEARCH_REQUEST_TIMEOUT,
        )
        .await
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn execute_guided_search_with_timeout(
        &self,
        input: &SearchInput,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        resolved_grounding_handle: Option<String>,
        checkout_scope: Option<CheckoutRoutingScope>,
        use_search_cache: bool,
        cache_key: String,
        guided_request_timeout: Duration,
    ) -> Result<ToolResult> {
        self.execute_guided_search_with_budget(
            input,
            workspace_id,
            project_id,
            resolved_grounding_handle,
            checkout_scope,
            use_search_cache,
            cache_key,
            GuidedExecutionBudget::new(tokio::time::Instant::now(), guided_request_timeout),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_guided_search_with_budget(
        &self,
        input: &SearchInput,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        resolved_grounding_handle: Option<String>,
        checkout_scope: Option<CheckoutRoutingScope>,
        use_search_cache: bool,
        cache_key: String,
        budget: GuidedExecutionBudget,
    ) -> Result<ToolResult> {
        let primary_timeout = budget.primary_remaining();
        let intent = input
            .intent
            .as_deref()
            .map(str::trim)
            .filter(|intent| !intent.is_empty());
        if intent.is_some_and(|intent| intent.chars().count() > 2_000) {
            return Err(Error::Validation(
                "intent must be at most 2000 characters for guided search".to_string(),
            ));
        }

        let request = GuidedSearchApiRequest {
            query: input.query.trim(),
            intent,
            workspace_id,
            project_id,
            installation_id: checkout_scope.as_ref().map(|scope| scope.installation_id),
            checkout_locator: checkout_scope
                .as_ref()
                .map(|scope| scope.checkout_locator.as_str()),
            grounding_handle: resolved_grounding_handle.as_deref(),
            limit: guided_search_limit(input),
        };
        let options = RequestOptions {
            workspace_id,
            timeout: Some(primary_timeout),
            retries: Some(0),
            ..Default::default()
        };

        let guided_result = if primary_timeout.is_zero() {
            Err(Error::Timeout(1))
        } else {
            match tokio::time::timeout(
                primary_timeout,
                self.client.post_with_options::<GuidedSearchApiResponse, _>(
                    "/search/guided",
                    request,
                    options,
                ),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(Error::Timeout(primary_timeout.as_secs().max(1))),
            }
        };

        match guided_result {
            Ok(mut response) => {
                if response.query.trim().is_empty() {
                    response.query = input.query.clone();
                }
                if response.degraded {
                    response.degradation_reason = Some(
                        stable_guided_degradation_reason(response.degradation_reason.as_deref())
                            .to_string(),
                    );
                }
                response.guidance_recovery_reason =
                    stable_guided_recovery_reason(response.guidance_recovery_reason.as_deref())
                        .map(str::to_string);
                let session_update_budget = budget.fallback_remaining();
                if !session_update_budget.is_zero()
                    && tokio::time::timeout(session_update_budget, async {
                        let session_state = self.session.state().await;
                        if response.grounding_handle.is_some()
                            && session_state.workspace_id == workspace_id
                            && session_state.project_id == project_id
                            && session_state.grounding_handle == resolved_grounding_handle
                        {
                            self.session
                                .set_grounding_handle(response.grounding_handle.clone())
                                .await;
                        }
                    })
                    .await
                    .is_err()
                {
                    // Session advancement is opportunistic. Never discard a
                    // successful raw-evidence response merely because this
                    // state update could not finish before finalization reserve.
                    tracing::warn!(
                        timeout_ms = budget.total.as_millis() as u64,
                        "guided session state update skipped at absolute deadline"
                    );
                }
                let degradation_reason = response
                    .degraded
                    .then(|| guided_degradation_message(response.degradation_reason.as_deref()));
                let (mut text, mut structured) = render_guided_search_response(
                    &response,
                    intent,
                    Some(guided_output_format(input)),
                    degradation_reason,
                );
                let checkout_scope_unconfirmed = checkout_scope.as_ref().is_some_and(|expected| {
                    !response.checkout_scope.as_ref().is_some_and(|actual| {
                        actual.matches(expected.installation_id, &expected.checkout_locator)
                    })
                });
                if checkout_scope_unconfirmed {
                    text.push_str(
                        "\n\n[CHECKOUT_SCOPE] Guided search served canonical project evidence, but the hosted service did not confirm the active checkout overlay.",
                    );
                    if let Some(object) = structured.as_object_mut() {
                        object.insert("checkout_scope_unconfirmed".to_string(), Value::Bool(true));
                    }
                }
                let (text, structured) = budget_search_tool_payload(text, structured);
                // An empty guided answer is not replayed: indexing may be
                // about to fill it (#463).
                if use_search_cache && !response.degraded && !response.results.is_empty() {
                    put_search_cache(cache_key, (text.clone(), structured.clone()));
                }
                metrics::counter!(
                    "mcp_search_calls_total",
                    "requested_mode" => "guided",
                    "executed_mode" => "guided",
                    "outcome" => if response.degraded { "degraded" } else { "hits" },
                )
                .increment(1);
                metrics::histogram!("mcp_guided_search_retrieval_latency_ms")
                    .record(response.retrieval_latency_ms as f64);
                metrics::histogram!("mcp_guided_search_navigator_latency_ms")
                    .record(response.navigator_latency_ms as f64);
                if response.degraded {
                    metrics::counter!(
                        "mcp_guided_search_degraded_total",
                        "reason" => guided_degradation_metric_reason(
                            response.degradation_reason.as_deref()
                        ),
                    )
                    .increment(1);
                }
                if let Some(reason) = response.guidance_recovery_reason.as_deref() {
                    metrics::counter!(
                        "mcp_guided_search_recovered_total",
                        "reason" => reason.to_string(),
                    )
                    .increment(1);
                }
                let mut result = bounded_existing_search_tool_result(ToolResult::with_structured(
                    text, structured,
                ));
                stamp_guided_total_latency(&mut result, budget);
                Ok(result)
            }
            Err(guided_error) => {
                // Older API deployments, transport failures, and a total
                // guided-request timeout must not strand the agent without
                // evidence. Fall back to the normal hybrid retrieval lane and
                // render it in the same raw-first contract.
                tracing::warn!(
                    error = %guided_error,
                    timeout_ms = budget.total.as_millis() as u64,
                    "guided search unavailable; falling back to hybrid evidence"
                );
                let fallback_params = SearchParams {
                    query: input.query.clone(),
                    cursor: None,
                    workspace_id,
                    project_id,
                    installation_id: checkout_scope.as_ref().map(|scope| scope.installation_id),
                    checkout_locator: checkout_scope
                        .as_ref()
                        .map(|scope| scope.checkout_locator.clone()),
                    limit: Some(guided_search_limit(input) as i64),
                    file_types: input.file_types.clone(),
                    include_content: Some(true),
                    output_format: Some("full".to_string()),
                    context_lines: input.context_lines,
                    content_max_chars: Some(
                        input.content_max_chars.unwrap_or(700).clamp(50, 10_000),
                    ),
                    exact_match_boost: input.exact_match_boost,
                    offset: input.offset,
                    include_memory: Some(false),
                    hot_paths_hint: None,
                    session_id: mcp_client::get_task_mcp_session_id(),
                    explain: None,
                    linked: None,
                };
                // One absolute MCP budget owns both attempts. Guided consumes
                // at most its primary share; hybrid receives only the wall
                // time still remaining and can never start a fresh 12s clock.
                let remaining = budget.fallback_remaining();
                let fallback_result = if remaining.is_zero() {
                    None
                } else {
                    Some(
                        tokio::time::timeout(
                            remaining,
                            execute_api_search_attempt(
                                &self.client,
                                SearchMode::Hybrid,
                                fallback_params,
                            ),
                        )
                        .await,
                    )
                };
                let (response, fallback_outcome, fallback_message) =
                    match fallback_result {
                        Some(Ok(Ok(attempt))) => (
                            guided_response_from_search_response(
                                &input.query,
                                workspace_id,
                                project_id,
                                attempt,
                            ),
                            "hybrid_evidence",
                            "Guided Search was unavailable; served hybrid raw evidence instead.",
                        ),
                        Some(Ok(Err(_))) => (
                            guided_response_from_search_response(
                                &input.query,
                                workspace_id,
                                project_id,
                                SearchResponse::default(),
                            ),
                            "hybrid_error",
                            "Guided Search and its bounded hybrid fallback were unavailable; retry the same guided search.",
                        ),
                        Some(Err(_)) => (
                            guided_response_from_search_response(
                                &input.query,
                                workspace_id,
                                project_id,
                                SearchResponse::default(),
                            ),
                            "hybrid_timeout",
                            "Guided Search and its bounded hybrid fallback exhausted the single MCP deadline; retry the same guided search.",
                        ),
                        None => (
                            guided_response_from_search_response(
                                &input.query,
                                workspace_id,
                                project_id,
                                SearchResponse::default(),
                            ),
                            "deadline_exhausted",
                            "Guided Search exhausted the single MCP deadline before hybrid fallback could run; retry the same guided search.",
                        ),
                    };
                let (text, mut structured) = render_guided_search_response(
                    &response,
                    intent,
                    Some(guided_output_format(input)),
                    Some(fallback_message),
                );
                if let Some(object) = structured.as_object_mut() {
                    object.insert("fallback_used".to_string(), Value::Bool(true));
                    object.insert(
                        "fallback_reason".to_string(),
                        Value::String(fallback_outcome.to_string()),
                    );
                }
                metrics::counter!(
                    "mcp_search_calls_total",
                    "requested_mode" => "guided",
                    "executed_mode" => "hybrid",
                    "outcome" => "degraded",
                )
                .increment(1);
                metrics::counter!(
                    "mcp_guided_search_degraded_total",
                    "reason" => "transport_fallback",
                )
                .increment(1);
                metrics::counter!(
                    "mcp_guided_search_transport_fallback_total",
                    "outcome" => fallback_outcome,
                )
                .increment(1);
                metrics::histogram!("mcp_guided_search_retrieval_latency_ms")
                    .record(response.retrieval_latency_ms.max(0) as f64);
                metrics::histogram!("mcp_guided_search_navigator_latency_ms").record(0.0);
                let mut result = bounded_search_tool_result(text, structured);
                stamp_guided_total_latency(&mut result, budget);
                Ok(result)
            }
        }
    }

    async fn atlas_plan_nudge(
        &self,
        product: mcp_types::atlas_layer::AtlasProductId,
        feature: &str,
    ) -> Option<ToolResult> {
        let state = self.session.state().await;
        let gate = gate_decision(product, state.atlas_remote_capabilities.as_ref());
        match gate {
            AtlasProductGate::DeniedByTier { tier_required } => {
                let current_plan = state
                    .account_context
                    .as_ref()
                    .and_then(|ctx| ctx.effective_plan.as_deref());
                Some(bounded_existing_search_tool_result(
                    ToolResult::plan_restricted(
                        feature,
                        current_plan,
                        tier_required.as_deref().unwrap_or("pro"),
                        true,
                    ),
                ))
            }
            AtlasProductGate::Allowed
            | AtlasProductGate::DeniedByEnvFlag
            | AtlasProductGate::NoHandshake => None,
        }
    }

    /// Atlas Vector Search with metadata-filter pushdown.
    /// Short-circuit handler for `mode = "vector"`.
    ///
    /// # Scope guidance
    ///
    /// `mode = "vector"` here is a **gap-coverage** route, not the
    /// primary semantic path. Atlas Vector Search is appropriate for:
    /// - archived data (the compatibility provider's Online Archive — search storage doesn't
    ///   carry cold transcripts), and
    /// - MongoDB-resident docs the server's search storage pipeline doesn't
    ///   index, and
    /// - vector queries that need MongoDB-side `$match` joins with
    ///   non-search storage metadata.
    ///
    /// For primary semantic search over code or `memory_events` (the
    /// vast majority of callers), **route to `mode = "semantic"`** —
    /// that hits ContextStream's existing search processing + search storage
    /// pipeline which is faster and higher recall than rebuilding the
    /// same retrieval atop Atlas. The handler below tells the caller
    /// this when the layer isn't available; we keep the callable
    /// surface here for the gap cases.
    async fn execute_atlas_vector(
        &self,
        query: &str,
        query_vector: Option<&[f32]>,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        limit: usize,
    ) -> Result<ToolResult> {
        if let Some(nudge) = self
            .atlas_plan_nudge(
                mcp_types::atlas_layer::AtlasProductId::Vector,
                "Filtered vector search",
            )
            .await
        {
            return Ok(nudge);
        }

        use mcp_types::atlas_layer::{AtlasVectorHit, AtlasVectorScope};

        let provider = match self.atlas_layer.vector() {
            Some(p) => p,
            None => {
                let note = if self.atlas_layer.is_enabled() {
                    "[VECTOR] filtered vector search unavailable for this deployment. \
                     For primary semantic search use mode=\"semantic\" (ContextStream's \
                     canonical semantic pipeline). Filtered vector search is gap-coverage \
                     only (archived transcripts and warm-tier-only data)."
                } else {
                    "[VECTOR] this deployment does not include filtered vector search; \
                     only available on hosted/remote deployments. For primary semantic \
                     search use mode=\"semantic\" — the canonical semantic pipeline \
                     works on every binary."
                };
                return Ok(bounded_search_tool_result(
                    note,
                    serde_json::json!({
                        "stages_used": ["vector_filtered"],
                        "available": false,
                        "results": [],
                        "primary_path": "mode=semantic",
                    }),
                ));
            }
        };

        let workspace_id = match workspace_id {
            Some(id) => id,
            None => {
                return Err(Error::Validation(
                    "vector search requires a resolved workspace_id".to_string(),
                ));
            }
        };

        // Parse `branch:`, `lang:`, `path:`, `recent:Nd`, `project:<uuid>`
        // tokens out of the query and strip them so the remaining text
        // is the intent for future server-side embedding.
        let (residual_query, parsed_filter, parsed_project_id) = parse_vector_filters(query);
        let mut scope = AtlasVectorScope::new(workspace_id);
        scope.filter = parsed_filter;
        if let Some(pid) = project_id.or(parsed_project_id) {
            scope.project_id = Some(pid);
        }

        let query_vector = match query_vector {
            Some(v) if !v.is_empty() => v.to_vec(),
            _ => {
                return Ok(bounded_search_tool_result(
                    format!(
                        "[VECTOR] query_vector is required for this call \
                         (text → embedding integration is pending a follow-on task). \
                         Parsed filters: {} Residual intent: `{}`",
                        summarize_filter(&scope),
                        residual_query.trim(),
                    ),
                    serde_json::json!({
                        "stages_used": ["vector_filtered"],
                        "available": true,
                        "requires": "query_vector",
                        "parsed_filter": &scope.filter,
                        "residual_query": residual_query.trim(),
                        "results": [],
                    }),
                ));
            }
        };

        let started = std::time::Instant::now();
        let hits: Vec<AtlasVectorHit> =
            match provider.vector_search(&query_vector, &scope, limit).await {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!(error = %e, "atlas-vector: provider call failed");
                    return Ok(bounded_search_tool_result(
                        format!("[VECTOR] error: {}", e),
                        serde_json::json!({
                            "stages_used": ["vector_filtered"],
                            "error": e.to_string(),
                            "results": [],
                        }),
                    ));
                }
            };
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let count = hits.len();
        let results: Vec<mcp_types::api::SearchResult> = hits
            .iter()
            .map(|h| mcp_types::api::SearchResult {
                id: h.id.clone(),
                title: h.title.clone(),
                content: None,
                score: Some(h.score),
                location: h.url.clone(),
                metadata: Some(serde_json::json!({
                    "collection": h.collection.as_str(),
                    "snippet": h.snippet,
                    "filter_metadata": h.metadata,
                })),
                origin: Some("vector_filtered".to_string()),
                ..Default::default()
            })
            .collect();

        let header = if count == 0 {
            format!(
                "[VECTOR] 0 hits for `{}` with filter {} ({}ms; index may be empty pending warm-tier search representations)",
                residual_query.trim(),
                summarize_filter(&scope),
                elapsed_ms
            )
        } else {
            let lines: Vec<String> = hits
                .iter()
                .take(10)
                .enumerate()
                .map(|(i, h)| {
                    format!(
                        "  {}. [{}] {} (score {:.3})",
                        i + 1,
                        h.collection.as_str(),
                        h.title.as_deref().unwrap_or("(untitled)"),
                        h.score
                    )
                })
                .collect();
            format!(
                "[VECTOR] {} hit(s) for `{}` with filter {} ({}ms)\n{}",
                count,
                residual_query.trim(),
                summarize_filter(&scope),
                elapsed_ms,
                lines.join("\n")
            )
        };

        let structured = serde_json::json!({
            "stages_used": ["vector_filtered"],
            "available": true,
            "query": query,
            "residual_query": residual_query.trim(),
            "parsed_filter": &scope.filter,
            "elapsed_ms": elapsed_ms,
            "result_count": count,
            "results": results,
        });
        Ok(bounded_search_tool_result(header, structured))
    }

    /// Atlas Search (Lucene) fuzzy/typo-tolerant text search.
    /// Short-circuit handler for `mode = "fuzzy"`.
    async fn execute_atlas_fuzzy(
        &self,
        query: &str,
        workspace_id: Option<Uuid>,
        project_id: Option<Uuid>,
        limit: usize,
    ) -> Result<ToolResult> {
        if let Some(nudge) = self
            .atlas_plan_nudge(
                mcp_types::atlas_layer::AtlasProductId::Search,
                "Fuzzy search",
            )
            .await
        {
            return Ok(nudge);
        }

        use mcp_types::atlas_layer::{AtlasSearchHit, AtlasSearchScope};

        let provider = match self.atlas_layer.search() {
            Some(p) => p,
            None => {
                let note = if self.atlas_layer.is_enabled() {
                    "[FUZZY] disabled (fuzzy search provider not available for this deployment)"
                } else {
                    "[FUZZY] disabled (this deployment does not include fuzzy search; \
                     only available on hosted/remote deployments). Falling back to \
                     keyword search is recommended via mode=\"keyword\"."
                };
                tracing::debug!(
                    enabled = self.atlas_layer.is_enabled(),
                    "atlas-fuzzy: provider unavailable; returning empty result with note"
                );
                return Ok(bounded_search_tool_result(
                    note,
                    serde_json::json!({
                        "stages_used": ["fuzzy_search"],
                        "available": false,
                        "results": [],
                    }),
                ));
            }
        };

        let workspace_id = match workspace_id {
            Some(id) => id,
            None => {
                return Err(Error::Validation(
                    "fuzzy search requires a resolved workspace_id".to_string(),
                ));
            }
        };

        let mut scope = AtlasSearchScope::new(workspace_id);
        if let Some(pid) = project_id {
            scope = scope.with_project(pid);
        }

        let started = std::time::Instant::now();
        let hits: Vec<AtlasSearchHit> = match provider.fuzzy_text_search(query, &scope, limit).await
        {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "atlas-fuzzy: provider call failed");
                return Ok(bounded_search_tool_result(
                    format!("[FUZZY] error: {}", e),
                    serde_json::json!({
                        "stages_used": ["fuzzy_search"],
                        "error": e.to_string(),
                        "results": [],
                    }),
                ));
            }
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let count = hits.len();
        let results: Vec<mcp_types::api::SearchResult> = hits
            .iter()
            .map(|h| mcp_types::api::SearchResult {
                id: h.id.clone(),
                title: h.title.clone(),
                content: h.content.clone(),
                score: Some(h.score),
                location: h.url.clone(),
                metadata: Some(serde_json::json!({
                    "collection": h.collection.as_str(),
                    "snippet": h.snippet,
                })),
                origin: Some("fuzzy_search".to_string()),
                ..Default::default()
            })
            .collect();

        let header = if count == 0 {
            format!(
                "[FUZZY] 0 fuzzy hits for `{}` ({}ms; index empty or no matches)",
                query, elapsed_ms
            )
        } else {
            let lines: Vec<String> = hits
                .iter()
                .take(10)
                .enumerate()
                .map(|(i, h)| {
                    format!(
                        "  {}. [{}] {} (score {:.3})",
                        i + 1,
                        h.collection.as_str(),
                        h.title.as_deref().unwrap_or("(untitled)"),
                        h.score
                    )
                })
                .collect();
            format!(
                "[FUZZY] {} fuzzy hit(s) for `{}` ({}ms)\n{}",
                count,
                query,
                elapsed_ms,
                lines.join("\n")
            )
        };

        let structured = serde_json::json!({
            "stages_used": ["fuzzy_search"],
            "available": true,
            "query": query,
            "elapsed_ms": elapsed_ms,
            "result_count": count,
            "results": results,
        });
        Ok(bounded_search_tool_result(header, structured))
    }
}

impl SearchTool {
    async fn execute_inner(
        &self,
        mut input: SearchInput,
        handler_started: tokio::time::Instant,
        guided_budget: Option<GuidedExecutionBudget>,
    ) -> Result<ToolResult> {
        // Validate the explicit protocol hint before index/network side effects.
        let explicit_tokenizer = normalize_search_tokenizer_hint(input.tokenizer.as_deref())?;

        #[cfg(test)]
        if let Some(budget) = guided_budget {
            if !budget.prework_delay.is_zero() {
                tokio::time::sleep(budget.prework_delay).await;
            }
        }

        // Fire-and-forget incremental index check (matches TypeScript behavior).
        self.index_keeper.tick();

        if input.query.trim().is_empty() {
            return Err(Error::Validation("query is required".to_string()));
        }
        if let Some(cursor) = input.cursor.as_deref() {
            if let Some(reason) = search_cursor_protocol_violation(cursor) {
                return Err(Error::Validation(format!(
                    "cursor protocol violation ({reason}): opaque cursor is {} bytes; maximum valid cursor size is {} bytes; request a fresh first page instead of truncating or modifying the cursor",
                    cursor.len(),
                    MAX_VALID_SEARCH_CURSOR_BYTES,
                )));
            }
        }

        // Fail fast when no auth is configured so callers don't wait on long HTTP timeouts.
        let search_config = self.client.config().await;
        if !search_config.has_auth() {
            return Err(Error::MissingCredentials);
        }
        // On the hosted HTTP gateway, caller-supplied folder paths must not drive
        // reads/writes of the gateway's own disk. Local filesystem enrichment and
        // probing stay enabled for stdio/local and an opted-in local gateway.
        let local_files_allowed = search_config.local_files_allowed();
        drop(search_config);

        // Auto-resolve workspace/project from session if not provided
        let state = self.session.state().await;
        let search_session_id = mcp_client::get_task_mcp_session_id()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                state
                    .session_id
                    .clone()
                    .filter(|value| !value.trim().is_empty())
            });
        let cached_model = if explicit_tokenizer.is_none() {
            search_session_id
                .as_deref()
                .and_then(mcp_session::session_model_cache::lookup)
        } else {
            None
        };
        let effective_tokenizer =
            resolve_search_tokenizer(explicit_tokenizer.as_deref(), cached_model.as_deref());
        let tokenizer_caller_scope = super::atlas_warm_cache::current_caller_cache_scope();
        let cohort_workspace_id = input
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| state.workspace_id.map(|id| id.to_string()));
        let cohort_project_id = input
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| state.project_id.map(|id| id.to_string()));
        let tokenizer_canary_key = search_tokenizer_canary_key(
            tokenizer_caller_scope.cache_identity(),
            cohort_workspace_id.as_deref(),
            cohort_project_id.as_deref(),
            search_session_id.as_deref(),
            &input,
        );
        let wire_response_context = crate::wire_tokens::current_wire_response_context();
        let tokenizer_decision = crate::wire_tokens::rollout_decision_for_context(
            effective_tokenizer.as_deref(),
            &tokenizer_canary_key,
            &wire_response_context,
        );
        wire_response_context.register_rollout_decision(tokenizer_decision);
        let tokenizer_cache_namespace =
            crate::wire_tokens::cache_namespace_for_decision(tokenizer_decision);
        let wire_tokenizer_policy = SearchWireTokenizerPolicy {
            decision: tokenizer_decision,
            context: wire_response_context,
        };
        let shared_scope = resolve_read_scope(
            &self.client,
            self.session.as_ref(),
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
        )
        .await?;

        let (requested_mode, mode_auto_selected, mode_reason) = resolve_mode(
            input.mode.as_deref(),
            &input.query,
            state.default_search_mode.as_deref(),
        );
        if input.cursor.is_some() && requested_mode != SearchMode::Refactor {
            return Err(Error::Validation(
                "cursor is only supported for mode=\"refactor\"; repeat the same refactor search and pass next_cursor back unchanged"
                    .to_string(),
            ));
        }
        // A question the code graph could answer ("who calls X"), and why
        // it is not asked when it is not: every answer of such a question
        // records `graph_outcome` (with `graph_billed` 0 when nothing was
        // sent), also the answers that return before the graph is
        // considered: a mode with an answer of its own, and the
        // rendered-result cache.
        use crate::domains::search_structure::{Asked, GraphFallback, GraphMiss, GraphPage};
        let structure_question = crate::domains::search_structure::structure_question(&input.query);
        if let Some(question) = &structure_question {
            record_stage("graph_question", Value::from(question.asked.as_str()));
        }
        let not_asked_why = |why: GraphFallback| {
            if structure_question.is_some() {
                record_stage("graph_billed", Value::from(0));
                record_stage("graph_outcome", Value::from(why.as_str()));
            }
        };

        // Fuzzy mode short-circuit: route directly to the atlas product
        // layer's fuzzy-search provider when available. Falls through to keyword
        // search with a degradation note when the compatibility layer is absent
        // (it answered an empty page saying fuzzy is "only available on hosted"
        // on the hosted gateway, #374).
        if matches!(requested_mode, SearchMode::Fuzzy) && self.atlas_layer.search().is_some() {
            not_asked_why(GraphFallback::RequestShape);
            let workspace_id = input
                .workspace_id
                .as_ref()
                .and_then(|s| Uuid::parse_str(s).ok())
                .or(shared_scope.workspace_id)
                .or(state.workspace_id);
            let project_id = input
                .project_id
                .as_ref()
                .and_then(|s| Uuid::parse_str(s).ok());
            let limit = input.limit.unwrap_or(20).max(1).min(50) as usize;
            let result = self
                .execute_atlas_fuzzy(&input.query, workspace_id, project_id, limit)
                .await?;
            return Ok(apply_search_wire_tokenizer(result, &wire_tokenizer_policy));
        }

        // Vector mode short-circuit: route to the legacy vector provider with
        // metadata filters parsed out of the query. Without one, semantic
        // search answers instead (#374).
        if matches!(requested_mode, SearchMode::Vector) && self.atlas_layer.vector().is_some() {
            not_asked_why(GraphFallback::RequestShape);
            let workspace_id = input
                .workspace_id
                .as_ref()
                .and_then(|s| Uuid::parse_str(s).ok())
                .or(shared_scope.workspace_id)
                .or(state.workspace_id);
            let project_id = input
                .project_id
                .as_ref()
                .and_then(|s| Uuid::parse_str(s).ok());
            let limit = input.limit.unwrap_or(20).max(1).min(50) as usize;
            let result = self
                .execute_atlas_vector(
                    &input.query,
                    input.query_vector.as_deref(),
                    workspace_id,
                    project_id,
                    limit,
                )
                .await?;
            return Ok(apply_search_wire_tokenizer(result, &wire_tokenizer_policy));
        }

        let explicit_workspace_id = input
            .workspace_id
            .as_ref()
            .and_then(|s| Uuid::parse_str(s).ok());
        let mut workspace_id = explicit_workspace_id
            .or(shared_scope.workspace_id)
            .or(state.workspace_id);
        // A search that names another workspace than the session's searches that
        // workspace. The session's project, and the projects its folder maps to,
        // belong to the session's own workspace: the only project that may narrow
        // the search is the one `resolve_read_scope` found in the named workspace
        // (#487). Sent with the named workspace, the session's project was what
        // the API searched.
        let names_other_workspace =
            explicit_workspace_id.is_some() && explicit_workspace_id != state.workspace_id;
        let session_project_id = state.project_id.filter(|_| !names_other_workspace);
        let requested_explicit_project_id = input
            .project_id
            .as_ref()
            .and_then(|s| Uuid::parse_str(s).ok());
        let mut explicit_project_id = requested_explicit_project_id;
        if shared_scope.note.is_some() {
            explicit_project_id = None;
        }
        let mut session_folder_path = normalize_search_root(state.folder_path.as_deref());
        // A search of another workspace takes nothing from this session's
        // checkout unless the checkout belongs to the named workspace: not its
        // checkout scope (the API answered from that checkout), its uncommitted
        // files, its local index, nor local text matches (#487).
        let local_checkout_allowed = !names_other_workspace
            || match session_folder_path.as_deref() {
                Some(path) => resolve_workspace(path)
                    .await
                    .is_some_and(|mapping| Some(mapping.workspace_id) == explicit_workspace_id),
                None => false,
            };
        if !local_checkout_allowed {
            session_folder_path = None;
        }
        let dirty_file_snapshot = read_dirty_file_snapshot(
            session_folder_path
                .as_deref()
                .filter(|_| local_files_allowed),
        );
        let mut local_git_worktree_dirty = dirty_file_snapshot.git_worktree_dirty;
        let mut activity_file_hints = dirty_file_snapshot.hints;
        let mut repair_file_hints = dirty_file_snapshot.repair_hints;
        let mut local_git_repository = session_folder_path
            .as_deref()
            .filter(|_| local_files_allowed)
            .and_then(local_git_remote_url)
            .as_deref()
            .and_then(repo_identity_key);
        let mut local_git_branch = session_folder_path
            .as_deref()
            .filter(|_| local_files_allowed)
            .and_then(git_branch_name);
        let mut local_git_commit_sha = session_folder_path
            .as_deref()
            .filter(|_| local_files_allowed)
            .and_then(git_head_sha);
        let mut activity_paths: Vec<String> = activity_file_hints
            .iter()
            .map(|hint| hint.display_path.clone())
            .collect();

        // Folder-scoped result-cache freshness. We read the local index
        // timestamp and whether the working tree has drifted from it (any
        // tracked file newer than the indexed snapshot) up front, so the cache
        // gate below can safely serve a folder-scoped repeat query when the
        // tree is in sync — and skip the cache the moment a local edit lands.
        let mut folder_index_indexed_at = match session_folder_path.as_deref() {
            Some(p) if local_files_allowed && Path::new(p).is_dir() => {
                read_local_index_entry(p).and_then(|e| e.indexed_at)
            }
            _ => None,
        };
        let mut folder_has_drift = session_folder_path.is_some()
            && !dirty_hints_indicating_drift(&repair_file_hints, folder_index_indexed_at)
                .is_empty();

        let mut resolved_folder_project_id = None;
        if let Some(ref path) = session_folder_path {
            if let Some(mapping) = resolve_workspace(path).await {
                if workspace_id.is_none() {
                    workspace_id = Some(mapping.workspace_id);
                }
                resolved_folder_project_id = mapping
                    .project_id
                    .filter(|id| !names_other_workspace || Some(*id) == shared_scope.project_id);
            }
        }
        let local_index_project_id = session_folder_path
            .as_deref()
            .and_then(ContextStreamClient::indexed_project_id_for_folder)
            .filter(|id| !names_other_workspace || Some(*id) == shared_scope.project_id);

        // `resolve_read_scope` already validates an explicit project against
        // the active workspace and records any correction in `note`. Do not
        // repeat the same ownership lookup here; the shared resolver remains
        // the single authorization/correction boundary for read tools.

        let mut local_twin_redirect: Option<LocalTwinRedirect> = None;
        let cross_machine_candidate_id = explicit_project_id
            .or(resolved_folder_project_id)
            .or(local_index_project_id)
            .or(shared_scope.project_id)
            .or(session_project_id);
        if let (Some(candidate_id), Some(active_folder)) =
            (cross_machine_candidate_id, session_folder_path.as_deref())
        {
            if let Ok(project) = self.client.get_project(candidate_id).await {
                if let Some(indexed_root) = project.path.as_deref() {
                    if !indexed_root_matches_local_folder(indexed_root, active_folder) {
                        if let Some(twin) =
                            find_local_twin(&project, workspace_id.or(project.workspace_id))
                        {
                            tracing::debug!(
                                source_project_id = %candidate_id,
                                target_project_id = %twin.project_id,
                                indexed_root = %indexed_root,
                                target_folder = %twin.folder_path,
                                "search scope redirected from cross-machine project to local twin"
                            );
                            self.index_keeper.maybe_trigger_duplicate_merge(
                                workspace_id.or(twin.workspace_id).or(project.workspace_id),
                                twin.project_id,
                                candidate_id,
                                &twin.folder_path,
                            );
                            local_twin_redirect = Some(LocalTwinRedirect {
                                source_project_id: candidate_id,
                                target_project_id: twin.project_id,
                                target_folder_path: twin.folder_path.clone(),
                                indexed_root: indexed_root.to_string(),
                            });
                            explicit_project_id = Some(twin.project_id);
                            if workspace_id.is_none() {
                                workspace_id = twin.workspace_id.or(project.workspace_id);
                            }
                            session_folder_path = Some(twin.folder_path.clone());
                            resolved_folder_project_id = Some(twin.project_id);
                            let dirty_file_snapshot =
                                read_dirty_file_snapshot(session_folder_path.as_deref());
                            local_git_worktree_dirty = dirty_file_snapshot.git_worktree_dirty;
                            activity_file_hints = dirty_file_snapshot.hints;
                            repair_file_hints = dirty_file_snapshot.repair_hints;
                            local_git_repository = session_folder_path
                                .as_deref()
                                .and_then(local_git_remote_url)
                                .as_deref()
                                .and_then(repo_identity_key);
                            local_git_branch =
                                session_folder_path.as_deref().and_then(git_branch_name);
                            local_git_commit_sha =
                                session_folder_path.as_deref().and_then(git_head_sha);
                            activity_paths = activity_file_hints
                                .iter()
                                .map(|hint| hint.display_path.clone())
                                .collect();
                            folder_index_indexed_at = match session_folder_path.as_deref() {
                                Some(p) if Path::new(p).is_dir() => {
                                    read_local_index_entry(p).and_then(|e| e.indexed_at)
                                }
                                _ => None,
                            };
                            folder_has_drift = session_folder_path.is_some()
                                && !dirty_hints_indicating_drift(
                                    &repair_file_hints,
                                    folder_index_indexed_at,
                                )
                                .is_empty();
                        }
                    }
                }
            }
        }

        let project_id =
            explicit_project_id.or_else(|| shared_scope.project_id.or(session_project_id));
        record_stage_ms("scope_ms", handler_started.elapsed());
        let preflight_started = Instant::now();
        let active_index_repair = maybe_repair_active_index_before_search(
            &self.client,
            workspace_id,
            explicit_project_id,
            resolved_folder_project_id,
            local_index_project_id,
            project_id,
            session_folder_path.as_deref(),
            &repair_file_hints,
        )
        .await;
        record_stage_ms("index_preflight_ms", preflight_started.elapsed());
        if active_index_repair.attempted {
            record_stage("index_repair", Value::Bool(active_index_repair.succeeded));
        }
        if active_index_repair.complete {
            folder_index_indexed_at = match session_folder_path.as_deref() {
                Some(p) if Path::new(p).is_dir() => {
                    read_local_index_entry(p).and_then(|e| e.indexed_at)
                }
                _ => None,
            };
            folder_has_drift = false;
        }
        let checkout_routing_scope = session_folder_path
            .as_deref()
            .and_then(ContextStreamClient::checkout_routing_scope);
        let checkout_scope_requested = session_folder_path.is_some();
        let checkout_scope_unroutable =
            checkout_scope_requested && checkout_routing_scope.is_none();

        let prefers_project_scope = explicit_project_id.is_some()
            || resolved_folder_project_id.is_some()
            || local_index_project_id.is_some()
            || project_id.is_some();
        let memory_query_intent = query_has_memory_intent(&input.query);
        let code_query_intent = query_has_code_intent(&input.query);
        let memory_decision = resolve_include_memory_decision(
            requested_mode,
            input.include_memory,
            prefers_project_scope,
            &input.query,
        );
        let include_memory = Some(memory_decision.enabled);
        let config = self.client.config().await;
        let (mut resolved_output_format, resolved_include_content) =
            resolve_output_preferences_for(&input, requested_mode, !mode_auto_selected);
        // Exact-text rows read like grep's: the API is asked for `minimal`
        // rows (each carries its line) while the answer's format stays
        // unnamed, so the text and the structured answer keep each line.
        let exact_line_rows =
            exact_text_line_rows(requested_mode, &input, resolved_output_format.as_deref());
        if exact_line_rows {
            resolved_output_format = Some("minimal".to_string());
        }
        // One format for the request, the text, the structured answer and the
        // kept answer: the one the caller named, else the compact one the
        // search resolved to. Every later reader takes it from `input`.
        if input.output_format.is_none() && requested_mode != SearchMode::Guided && !exact_line_rows
        {
            input.output_format = resolved_output_format
                .clone()
                .filter(|format| !format.eq_ignore_ascii_case("full"));
        }
        let count_only_output = input
            .output_format
            .as_deref()
            .or(resolved_output_format.as_deref())
            .is_some_and(|format| format.trim().eq_ignore_ascii_case("count"));
        let resolved_limit = if requested_mode == SearchMode::Guided {
            Some(guided_search_limit(&input) as i64)
        } else if exact_line_rows && input.limit.is_none() && !search_limit_chosen(&config) {
            Some(EXACT_TEXT_FIRST_PAGE_ROWS)
        } else {
            resolve_search_limit(&input, config.search_limit)
        };
        let resolved_content_max_chars =
            resolve_search_content_max_chars(&input, config.search_max_chars);
        let resolved_context_lines = resolve_search_context_lines(&input);
        let resolved_exact_match_boost = resolve_exact_match_boost(&input);
        let resolved_offset = resolve_search_offset(&input);
        let resolved_include_vcs = input
            .include_vcs
            .unwrap_or_else(|| query_has_vcs_signal(&input.query));
        let hot_paths_hint = build_hot_paths_hint(&input.query, &activity_paths);
        let cache_shapers = ResolvedSearchCacheShapers {
            limit: resolved_limit,
            offset: resolved_offset,
            file_types: input.file_types.clone().unwrap_or_default(),
            include_content: resolved_include_content,
            include_memory: memory_decision.enabled,
            include_vcs: resolved_include_vcs,
            output_format: resolved_output_format.clone(),
            context_lines: resolved_context_lines,
            content_max_chars: resolved_content_max_chars,
            exact_match_boost: resolved_exact_match_boost,
            hot_paths_identity: hot_paths_cache_identity(hot_paths_hint.as_ref()),
        };

        // Cache check: same scope + query + mode + filters within the
        // warm window → return the prior rendered result with a compact
        // [SEARCH_CACHED] marker. This must run after stale explicit
        // project validation so a cached response cannot pin the search to
        // a project_id that has just been rejected or auto-corrected.
        //
        // For local folder-scoped searches, correctness beats the warm-cache
        // win: the user may have edited files since the previous identical
        // query, and a rendered response cache would replay stale snippets.
        let cache_project_id = effective_search_cache_project_id(
            explicit_project_id,
            resolved_folder_project_id,
            local_index_project_id,
            project_id,
        );
        let caller_cache_scope = super::atlas_warm_cache::current_caller_cache_scope();
        let caller_cache_identity = caller_cache_scope.cache_identity();
        let project_ignore_fingerprint = project_ignore_cache_fingerprint(
            session_folder_path
                .as_deref()
                .filter(|_| local_files_allowed),
        );
        let use_search_cache = caller_cache_identity.is_some()
            && project_ignore_fingerprint.is_some()
            && !checkout_scope_unroutable
            && should_use_search_cache(session_folder_path.as_deref(), folder_has_drift);
        // Resolve once immediately before cache identity construction. The
        // exact same opaque handle is forwarded on a miss; only its SHA-256
        // digest enters the Guided cache key. Non-Guided modes intentionally
        // ignore this session state.
        let resolved_guided_grounding_handle = if requested_mode == SearchMode::Guided {
            self.session.state().await.grounding_handle
        } else {
            None
        };
        let local_checkout_identity = local_checkout_cache_identity(
            session_folder_path.as_deref(),
            local_git_repository.as_deref(),
            local_git_branch.as_deref(),
            local_git_commit_sha.as_deref(),
        );
        let checkout_cache_identity = checkout_routing_scope
            .as_ref()
            .map(|scope| scope.checkout_locator.as_str())
            .or(local_checkout_identity.as_deref());
        let base_cache_key = build_search_cache_key_with_tokenizer(
            workspace_id,
            cache_project_id,
            &input,
            requested_mode,
            resolved_guided_grounding_handle.as_deref(),
            &cache_shapers,
            folder_index_indexed_at,
            checkout_cache_identity,
            &tokenizer_cache_namespace,
        );
        let cache_key = caller_cache_identity
            .map(|identity| {
                caller_scoped_search_cache_key(
                    &format!(
                        "{base_cache_key}:ignore:{}",
                        project_ignore_fingerprint.as_deref().unwrap_or_default()
                    ),
                    identity,
                )
            })
            .unwrap_or_default();
        record_search_cache_decision(
            use_search_cache,
            caller_cache_identity.is_some(),
            project_ignore_fingerprint.is_some(),
            checkout_scope_unroutable,
            folder_has_drift,
        );
        // "Who calls X", X one function written as code, is answered from
        // the code graph when the caller left the mode to the tool and asked
        // for nothing a graph answer does not hold (content, context lines,
        // memory or VCS rows, a file type filter, a cursor). Whatever the
        // graph cannot say for sure is the ordinary search below, unchanged.
        // Decided before the result cache is read, so that a cached answer
        // records the same reason as an uncached one.
        let graph_can_serve = input
            .output_format
            .as_deref()
            .is_none_or(|format| format == "minimal")
            && match input.mode.as_deref().map(str::trim) {
                // No mode named: the workspace's default decides, and a
                // default of `auto` leaves the mode to the tool as none does.
                None | Some("") => state
                    .default_search_mode
                    .as_deref()
                    .is_none_or(|mode| mode.trim().eq_ignore_ascii_case("auto")),
                Some(mode) => mode.eq_ignore_ascii_case("auto"),
            }
            && input.explain != Some(true)
            && input.include_content != Some(true)
            && input.include_memory != Some(true)
            && input.include_vcs != Some(true)
            && input.context_lines.is_none_or(|lines| lines <= 0)
            && input.content_max_chars.is_none()
            && input.query_vector.is_none()
            && input.cursor.is_none()
            && input.file_types.as_ref().is_none_or(Vec::is_empty);
        if use_search_cache {
            if let Some((cached_text, mut cached_structured)) = search_cache().get(&cache_key) {
                let text_only = cached_structured
                    .as_object_mut()
                    .and_then(|object| object.remove(TEXT_ONLY_CACHE_KEY))
                    .is_some();
                tracing::debug!("search cache hit");
                record_stage("cache", Value::from("hit"));
                // The cache holds ordinary answers only (a graph answer
                // returns before it is kept). A request the graph could not
                // serve records that, cached or not.
                not_asked_why(if graph_can_serve {
                    GraphFallback::Cached
                } else {
                    GraphFallback::RequestShape
                });
                // A rendered-result cache hit is read-only with respect to
                // session grounding state. The key is already partitioned by
                // the current input handle; replaying the cached response's
                // output handle could roll a concurrently advanced session
                // backward.
                let marked = if requested_mode == SearchMode::Guided {
                    // Preserve Guided Search's evidence-first wire contract
                    // even on a rendered-result cache hit.
                    format!(
                        "{}\n[SEARCH_CACHED] Reused the previous identical guided result (<{}s old).",
                        cached_text,
                        SEARCH_CACHE_TTL.as_secs(),
                    )
                } else {
                    format!(
                        "[SEARCH_CACHED] Same `{}` search as the previous identical call (<{}s ago); \
                     returning cached result. Change query/mode/filters to refresh.\n\n{}",
                        requested_mode.as_str(),
                        SEARCH_CACHE_TTL.as_secs(),
                        cached_text
                    )
                };
                let cached_result = bounded_search_tool_result(marked, cached_structured);
                if requested_mode == SearchMode::Guided {
                    let budget = guided_budget.unwrap_or_else(|| {
                        GuidedExecutionBudget::new(handler_started, GUIDED_SEARCH_REQUEST_TIMEOUT)
                    });
                    let timeout_result = guided_deadline_exhausted_result(
                        &input,
                        workspace_id,
                        cache_project_id,
                        budget,
                    );
                    let result = finalize_guided_search_result(
                        cached_result,
                        timeout_result,
                        wire_tokenizer_policy.clone(),
                        budget,
                    )
                    .await;
                    record_guided_total_latency(&result, budget);
                    return Ok(result);
                }
                let result = apply_search_wire_tokenizer(cached_result, &wire_tokenizer_policy);
                return Ok(if text_only {
                    result.mark_text_is_the_answer()
                } else {
                    result
                });
            }
        }
        if requested_mode == SearchMode::Guided {
            not_asked_why(GraphFallback::RequestShape);
            let budget = guided_budget.unwrap_or_else(|| {
                GuidedExecutionBudget::new(handler_started, GUIDED_SEARCH_REQUEST_TIMEOUT)
            });
            let mut result = self
                .execute_guided_search_with_budget(
                    &input,
                    workspace_id,
                    cache_project_id,
                    resolved_guided_grounding_handle,
                    checkout_routing_scope.clone(),
                    use_search_cache,
                    cache_key,
                    budget,
                )
                .await?;
            if checkout_scope_unroutable {
                result = mark_checkout_scope_unconfirmed(result);
            }
            let timeout_result =
                guided_deadline_exhausted_result(&input, workspace_id, cache_project_id, budget);
            let result = finalize_guided_search_result(
                result,
                timeout_result,
                wire_tokenizer_policy.clone(),
                budget,
            )
            .await;
            record_guided_total_latency(&result, budget);
            return Ok(result);
        }
        // The single active-index preflight above owns bounded exact repair.
        // Keeping one entry point prevents duplicate uploads and guarantees
        // that retrieval waits at most ACTIVE_INDEX_PREFLIGHT_TIMEOUT once.
        let sync_drift_note = if active_index_repair.reason.as_deref() == Some("drift") {
            if active_index_repair.complete {
                Some(format!(
                    "{} locally changed file(s) were indexed before this search, so it includes them.",
                    active_index_repair.changed_file_count
                ))
            } else {
                Some(format!(
                    "{} file(s) changed locally and may not be indexed yet; results can lag those edits for a moment.",
                    active_index_repair.changed_file_count
                ))
            }
        } else {
            None
        };

        let mut candidate_project_ids: Vec<Option<Uuid>> = Vec::new();

        if let Some(id) = explicit_project_id {
            push_unique_project_candidate(&mut candidate_project_ids, Some(id));
            // Do not let a stale session folder silently redirect a valid
            // explicit project-scoped search into another project.
            if local_index_project_id == Some(id) {
                push_unique_project_candidate(&mut candidate_project_ids, local_index_project_id);
            }
            if resolved_folder_project_id == Some(id) {
                push_unique_project_candidate(
                    &mut candidate_project_ids,
                    resolved_folder_project_id,
                );
            }
            push_unique_project_candidate(&mut candidate_project_ids, project_id);
        } else {
            // Folder pin wins: an explicit `.contextstream/config.json`
            // project pin is the user's declared intent for this checkout and
            // must be tried before the local index mapping or inherited
            // session scope. Reroutes past the pin are flagged loudly below
            // via [PROJECT_ROUTING].
            //
            // Only known projects are candidates here. A missing folder pin or
            // local index (always the case on the hosted gateway, which has no
            // checkout on disk) must not queue a workspace-wide `None` search
            // ahead of the session's project: its hits would win and show
            // other projects' files as this checkout's (#180).
            for candidate in [
                resolved_folder_project_id,
                local_index_project_id,
                project_id,
            ]
            .into_iter()
            .flatten()
            {
                push_unique_project_candidate(&mut candidate_project_ids, Some(candidate));
            }
            if candidate_project_ids.is_empty() {
                push_unique_project_candidate(&mut candidate_project_ids, None);
            }
        }

        let mut team_scope_note: Option<String> = None;
        if requested_mode == SearchMode::Team {
            team_scope_note = expand_team_project_candidates(
                &self.client,
                workspace_id,
                &mut candidate_project_ids,
            )
            .await;
        }
        // The session's related projects are its own working set, not the named
        // workspace's (#487).
        if requested_mode != SearchMode::Team
            && explicit_project_id.is_none()
            && !names_other_workspace
        {
            for related_id in &shared_scope.related_project_ids {
                push_unique_project_candidate(&mut candidate_project_ids, Some(*related_id));
            }
        }

        // Exhaustive search scans one project, and the API refuses it without
        // one (400 "exhaustive search requires project_id scope"). That 400
        // read as a stale project: a workspace-scope retry failed the same
        // way, and the call ended "Project not found for current context", a
        // customer's hosted call with no project in scope (2026-10-30). Search
        // the workspace's only project, or say which projects there are.
        let mut exhaustive_scope_note: Option<String> = None;
        if requested_mode == SearchMode::Exhaustive
            && candidate_project_ids.iter().all(Option::is_none)
        {
            let (id, name) = exhaustive_project_fallback(&self.client, workspace_id).await?;
            candidate_project_ids = vec![Some(id)];
            exhaustive_scope_note = Some(format!(
                "Searched {name} ({id}), the only project in this workspace: exhaustive search \
                 scans one project. Pass project_id to search another."
            ));
        }

        let has_project_scope_candidates = candidate_project_ids.iter().any(|id| id.is_some());
        if should_allow_workspace_scope_fallback(
            requested_mode,
            &input.query,
            has_project_scope_candidates,
        ) && !candidate_project_ids.contains(&None)
        {
            candidate_project_ids.push(None);
        }

        let base_params = SearchParams {
            query: input.query.clone(),
            cursor: input.cursor.clone(),
            workspace_id,
            project_id: None,
            // Durable session identity so the backend can rehydrate the
            // session's init-resolved scope when no project id survives the
            // gateway's in-memory state.
            session_id: state
                .session_id
                .clone()
                .filter(|value| !value.is_empty())
                .or_else(mcp_client::get_task_mcp_session_id),
            installation_id: checkout_routing_scope
                .as_ref()
                .map(|scope| scope.installation_id),
            checkout_locator: checkout_routing_scope
                .as_ref()
                .map(|scope| scope.checkout_locator.clone()),
            limit: resolved_limit,
            file_types: input.file_types.clone(),
            include_content: resolved_include_content,
            output_format: resolved_output_format,
            context_lines: resolved_context_lines,
            content_max_chars: Some(resolved_content_max_chars),
            exact_match_boost: resolved_exact_match_boost,
            offset: resolved_offset,
            include_memory,
            hot_paths_hint: hot_paths_hint.clone(),
            // The complete answer was asked for: the API keeps what it leaves
            // out of a compact format's answer.
            explain: (input.explain == Some(true)).then_some(true),
            linked: None,
        };
        let allow_broad_fallbacks = input.cursor.is_none()
            && mode_auto_selected
            && !is_identifier_query(&input.query)
            && !looks_like_symbol_anchor_query(&input.query);
        // A callers question the auto mode sent to keyword is searched for the
        // name it asks about: no line holds the question as written, and the
        // API's literal check of the sentence would open the answer with "no
        // indexed file contains this text" (cold review of the keyword route,
        // R-M1). Asked for keyword by name, the search is the caller's text.
        let callers_keyword_name = (mode_auto_selected && requested_mode == SearchMode::Keyword)
            .then(|| crate::domains::search_structure::callers_keyword_name(&input.query))
            .flatten();
        // Cross-project working set: the related projects of the project this
        // search will most likely resolve to are searched beside the primary
        // search, not after it, so the answer waits for them at most
        // RELATED_GRACE_AFTER_PRIMARY once its own result is ready.
        let related_pass_allowed = input.cursor.is_none()
            && input.offset.unwrap_or(0) == 0
            && !matches!(
                requested_mode,
                SearchMode::Team | SearchMode::Refactor | SearchMode::Crawl
            );
        if !graph_can_serve {
            not_asked_why(GraphFallback::RequestShape);
        }
        let graph_question = structure_question.is_some();
        let structure_question = structure_question.clone().filter(|_| graph_can_serve);
        // The session's own workspace and project: what init (or a project
        // tool, scope recovery, a search with a folder) bound, else what the
        // connection names in its headers, which is what the scope step
        // searches when nothing bound a project. A header project is the
        // session's only when no other workspace was bound.
        //
        // That workspace filter is not what keeps the graph from answering
        // for a project the caller may not read: `graph_answer_project`
        // asks only for `searched_first`, the project the scope step read
        // with the caller's own credentials and the ordinary search tries
        // first. The filter only declines a header project beside another
        // bound workspace (or with no workspace header), and then the
        // reason recorded is `no_session_project` even though the search
        // had a project; a config default project is not counted either.
        // Do not loosen the `searched_first` check on the strength of it.
        let header_scope = mcp_client::get_task_auth_override();
        let header_workspace = header_scope.as_ref().and_then(|auth| auth.workspace_id);
        let own_workspace = state.workspace_id.or(header_workspace);
        let own_project = state.project_id.or_else(|| {
            header_scope
                .as_ref()
                .and_then(|auth| auth.project_id)
                .filter(|_| {
                    state
                        .workspace_id
                        .is_none_or(|bound| Some(bound) == header_workspace)
                })
        });
        // Only the session's own project, asked without naming another and
        // neither replaced nor corrected on the way; and only when the
        // session's checkout, if it has one, is that project's. What the
        // request named (a project by its id, with spaces around it or not,
        // or by its name; a workspace) is what the scope step read.
        let scope_changed = if explicit_workspace_id
            .into_iter()
            .chain(shared_scope.requested_workspace_id)
            .any(|named| Some(named) != own_workspace)
        {
            Some(GraphFallback::OtherWorkspace)
        } else if shared_scope.note.is_some() {
            Some(GraphFallback::ScopeCorrected)
        } else if local_twin_redirect.is_some() {
            Some(GraphFallback::LocalTwin)
        } else {
            None
        };
        let searched_first = candidate_project_ids.first().copied().flatten();
        let of_checkout = [resolved_folder_project_id, local_index_project_id];
        let graph_project = graph_answer_project(
            own_project.filter(|_| scope_changed.is_none()),
            shared_scope.requested_project_id,
            searched_first,
            of_checkout,
        );
        if structure_question.is_some() && graph_project.is_none() {
            not_asked_why(scope_changed.unwrap_or_else(|| {
                graph_project_miss(
                    own_project,
                    shared_scope.requested_project_id,
                    searched_first,
                )
            }));
        }
        let mut graph_note: Option<String> = None;
        let graph_offset = input.offset.unwrap_or(0).max(0) as usize;
        // A checkout with edits the graph has not seen is not asked, nor, on
        // a local checkout, one whose indexed root is not known (the graph's
        // paths are checked against the folder the project is indexed
        // from): nothing is sent, and past the first page the answer says
        // the graph gave no answer there.
        let graph_ask = structure_question
            .zip(graph_project)
            .and_then(|(question, project)| {
                let mut not_asked = |why: GraphFallback| {
                    not_asked_why(why);
                    graph_note = GraphMiss::from(why).said_for(&question, graph_offset);
                };
                if folder_has_drift {
                    not_asked(GraphFallback::LocalEdits);
                    return None;
                }
                let opened_in = session_folder_path
                    .as_deref()
                    .map(Path::new)
                    .filter(|folder| local_files_allowed && folder.is_dir());
                let indexed_root = match opened_in {
                    Some(folder) => {
                        let root = indexed_checkout_root(folder, own_workspace, project);
                        if root.is_none() {
                            not_asked(GraphFallback::RootUnknown);
                        }
                        Some(root?)
                    }
                    None => None,
                };
                Some((question, project, indexed_root))
            });
        if let Some((question, project, indexed_root)) = graph_ask {
            let local_folder = indexed_root.as_deref();
            // Who calls it from the graph's usages; what changing it breaks
            // from its impact analysis. Both answer in the same shape, under
            // the same rules.
            let asked: std::result::Result<Box<dyn GraphPage>, GraphMiss> = {
                let _graph_stage = StageTimer::new("graph_wait_ms");
                match question.asked {
                    Asked::Callers => crate::domains::search_structure::answer_structure_question(
                        &self.client,
                        project,
                        &question,
                        graph_offset,
                        STRUCTURE_WAIT,
                    )
                    .await
                    .map(|page| Box::new(page) as Box<dyn GraphPage>),
                    Asked::Impact => crate::domains::search_structure::answer_impact_question(
                        &self.client,
                        project,
                        &question,
                        graph_offset,
                        STRUCTURE_WAIT,
                    )
                    .await
                    .map(|page| Box::new(page) as Box<dyn GraphPage>),
                }
            };
            let answered = asked.and_then(|page| {
                let limit = resolved_limit.unwrap_or(10).clamp(1, 100) as usize;
                let minimal = input.output_format.as_deref() == Some("minimal");
                let (text, structured) = fit_graph_answer(page.as_ref(), limit, minimal)
                    .ok_or(GraphFallback::DoesNotFit)?;
                let shown = structured["results"].as_array().map_or(0, Vec::len);
                // All of the answer's paths are in the checkout, or the
                // answer is not given: nothing is pruned or recounted.
                if !all_in_checkout(local_folder, page.shown_paths(shown).into_iter()) {
                    return Err(GraphFallback::LocalPaths.into());
                }
                let result = apply_search_wire_tokenizer(
                    bounded_existing_search_tool_result(ToolResult::with_structured(
                        text.clone(),
                        structured.clone(),
                    )),
                    &wire_tokenizer_policy,
                );
                // Nothing was cut after the answer was built. A client
                // that takes no structured content gets the text, which
                // holds the whole answer: every row with its id, file,
                // line and the definitions it calls, the count and the
                // continuation.
                let sent = result.structured_content.as_ref();
                let structured_kept = !mcp_types::tool::structured_content_enabled()
                    || (sent.map(|sent| &sent["results"]) == Some(&structured["results"])
                        && sent.map(|sent| &sent["next_offset"])
                            == Some(&structured["next_offset"]));
                if search_result_text(&result) != text || !structured_kept {
                    return Err(GraphFallback::DoesNotFit.into());
                }
                Ok((result, shown))
            });
            match answered {
                Ok((result, shown)) => {
                    record_stage("graph_outcome", Value::from("answered"));
                    record_stage("graph_rows", Value::from(shown as u64));
                    record_stage_ms("handler_ms", handler_started.elapsed());
                    return Ok(result);
                }
                Err(miss) => {
                    // A note that rests on a path the checkout does not
                    // show is not said, and nothing is said in its place.
                    let why = if all_in_checkout(
                        local_folder,
                        miss.note_paths.iter().map(String::as_str),
                    ) {
                        miss.why
                    } else {
                        GraphFallback::LocalPaths
                    };
                    record_stage("graph_outcome", Value::from(why.as_str()));
                    // What the ordinary answer says of the graph, if
                    // anything: one sentence, each fact in its own words.
                    graph_note = GraphMiss { why, ..miss }.said_for(&question, graph_offset);
                }
            }
        }
        type SelectedSearchAttempt = (
            usize,
            Option<Uuid>,
            SearchResponse,
            SearchMode,
            Option<String>,
        );
        record_stage_ms("pre_search_ms", handler_started.elapsed());
        let primary_started = Instant::now();
        let mut selected: Option<SelectedSearchAttempt> = None;
        // Try the primary project once, before any legacy candidate or
        // related-project fan-out. A successful page, even empty, is final.
        let auto_project = explore_project(
            self.server_auto_route,
            mode_auto_selected,
            requested_mode,
            searched_first.filter(|_| prefers_project_scope),
            &base_params,
            graph_question,
        );
        if let Some(project) = auto_project {
            let params = SearchParams {
                project_id: Some(project),
                ..base_params.clone()
            };
            match run_explore(&self.client, params).await {
                Ok((page, mode, note)) => selected = Some((0, Some(project), page, mode, note)),
                Err(err) if explore_can_fall_back(&err) => {}
                Err(err) => return Err(err),
            }
        }
        let server_answer = selected.is_some();
        let explore_fell_back = auto_project.is_some() && !server_answer;
        let allow_broad_fallbacks = !server_answer && allow_broad_fallbacks;
        let related_pass_allowed = !server_answer && related_pass_allowed;
        let mut related_pass = related_pass_allowed
            .then(|| candidate_project_ids.iter().flatten().next().copied())
            .flatten()
            .map(|primary| {
                RelatedSearchPass::start(
                    &self.client,
                    requested_mode,
                    &base_params,
                    &input.query,
                    callers_keyword_name.as_deref(),
                    primary,
                )
            });
        // Keep the concrete client mode available for every compatibility
        // attempt, including a related pass after project recovery.
        let reported_request = if auto_project.is_some() {
            SearchMode::Auto
        } else {
            requested_mode
        };
        let mut fallback_stages: Vec<String> = Vec::new();
        push_fallback_stage(
            &mut fallback_stages,
            format!("requested:{}", reported_request.as_str()),
        );
        if let Some((_, _, _, mode, _)) = selected.as_ref() {
            push_fallback_stage(&mut fallback_stages, format!("explore:{}", mode.as_str()));
        } else if explore_fell_back {
            push_fallback_stage(&mut fallback_stages, "explore:client_fallback".to_string());
        }

        // Phase 3: For identifier queries, spawn local ripgrep in parallel with
        // the API call so we have local results ready without extra latency.
        let parallel_local_handle =
            if !server_answer && local_files_allowed && is_identifier_query(&input.query) {
                if let Some(ref sfp) = session_folder_path {
                    let folder = PathBuf::from(sfp.clone());
                    let query_clone = input.query.clone();
                    let file_type_filter_clone =
                        normalize_file_type_filter(input.file_types.as_deref());
                    let ctx_lines = resolved_context_lines.unwrap_or(0) as usize;
                    let max_chars = resolved_content_max_chars.max(50) as usize;
                    Some(tokio::task::spawn_blocking(move || {
                        local_keyword_enrich_checked(
                            &folder,
                            &query_clone,
                            &HashSet::new(),
                            file_type_filter_clone.as_ref(),
                            ctx_lines,
                            max_chars,
                            false,
                        )
                    }))
                } else {
                    None
                }
            } else {
                None
            };

        let mut explicit_scope_had_no_results = false;
        let mut last_candidate_error: Option<(Option<Uuid>, String)> = None;
        let client_candidates = if server_answer {
            &[][..]
        } else {
            &candidate_project_ids[..]
        };
        for (idx, candidate_project_id) in client_candidates.iter().enumerate() {
            let mut params = base_params.clone();
            params.project_id = *candidate_project_id;

            match run_search_for_mode(
                &self.client,
                requested_mode,
                params,
                &input.query,
                callers_keyword_name.as_deref(),
                allow_broad_fallbacks,
            )
            .await
            {
                Ok((result, executed_mode, mode_fallback_note)) => {
                    push_fallback_stage(
                        &mut fallback_stages,
                        format!("candidate:{}:{}", idx, executed_mode.as_str()),
                    );
                    // When the API reports scope invalid (e.g. project_access_denied),
                    // skip this candidate and try the next one rather than returning
                    // an empty result with an error message.
                    if !result.scope_is_valid() {
                        if selected.is_none() {
                            selected = Some((
                                idx,
                                *candidate_project_id,
                                result,
                                executed_mode,
                                mode_fallback_note,
                            ));
                        }
                        continue;
                    }

                    let has_hits = !result.results.is_empty() || result.total.unwrap_or(0) > 0;

                    if explicit_project_id.is_some() && idx == 0 && !has_hits {
                        explicit_scope_had_no_results = true;
                    }

                    if has_hits {
                        selected = Some((
                            idx,
                            *candidate_project_id,
                            result,
                            executed_mode,
                            mode_fallback_note,
                        ));
                        break;
                    }

                    if selected.is_none() {
                        selected = Some((
                            idx,
                            *candidate_project_id,
                            result,
                            executed_mode,
                            mode_fallback_note,
                        ));
                    }
                }
                // A refused key is not a stale project: every candidate and
                // the workspace retry fail the same way, and the call ended
                // "Project not found … call init" (#386).
                Err(err) if err.is_key_refusal() => return Err(err),
                Err(err) if is_not_found_error(&err) || is_access_denied_error(&err) => {
                    last_candidate_error = Some((*candidate_project_id, err.to_string()));
                    continue;
                }
                Err(err) => return Err(err),
            }
        }

        // Self-heal: when every project-scoped candidate returned NotFound /
        // Forbidden, the most common cause is a stale `project_id` from the
        // session (e.g. project was renamed, the agent switched workspaces,
        // or `init` was never called in this folder). Returning a hard
        // validation error there forces the agent to recover with a follow-up
        // `init` call — which most agents won't do mid-task. Falling back to
        // a workspace-scoped search instead lets the call succeed with a
        // soft note, matching the resilience the user asked for.
        // A project the read scope confirmed is never widened for a non-team
        // query (#180); only an unconfirmed, possibly stale one self-heals.
        let can_retry_broader_scope = can_retry_broader_scope_after_project_failures(
            requested_mode,
            &input.query,
            explicit_project_id,
            shared_scope.project_id,
            &candidate_project_ids,
            explicit_workspace_id,
            base_params.workspace_id,
        );
        if selected.is_none() && can_retry_broader_scope {
            let mut workspace_params = base_params.clone();
            workspace_params.project_id = None;
            let dropped_workspace_id = if explicit_workspace_id.is_none() {
                let dropped = workspace_params.workspace_id;
                workspace_params.workspace_id = None;
                dropped
            } else {
                None
            };
            if let Ok((fallback_result, fallback_mode, fallback_note)) = run_search_for_mode(
                &self.client,
                requested_mode,
                workspace_params,
                &input.query,
                callers_keyword_name.as_deref(),
                allow_broad_fallbacks,
            )
            .await
            {
                push_fallback_stage(
                    &mut fallback_stages,
                    format!("workspace_scope_retry:{}", fallback_mode.as_str()),
                );
                let recovery_note =
                    "Project scope was unresolvable in this session — falling back to a broader search scope. \
                     Call init() in this folder (or pass project_id explicitly) to restore project-scoped results.";
                let recovery_note = if let Some(dropped) = dropped_workspace_id {
                    format!(
                        "{} Dropped inherited workspace_id {} for this retry because it may be stale or inaccessible.",
                        recovery_note, dropped
                    )
                } else {
                    recovery_note.to_string()
                };
                let combined_note = match fallback_note {
                    Some(existing) => Some(format!("{} {}", recovery_note, existing)),
                    None => Some(recovery_note),
                };
                selected = Some((
                    candidate_project_ids.len(),
                    None,
                    fallback_result,
                    fallback_mode,
                    combined_note,
                ));
            }
        }

        record_stage_ms("primary_ms", primary_started.elapsed());
        if let Some((index, _, response, mode, _)) = selected.as_ref() {
            record_stage("primary_candidate", Value::from(*index as u64));
            record_stage("primary_mode", Value::from(mode.as_str()));
            if let Some(api_ms) = response.query_time_ms {
                record_stage("primary_api_query_ms", Value::from(api_ms));
            }
        }
        let (
            resolved_candidate_index,
            resolved_project_id,
            mut result,
            mut executed_mode,
            mut mode_fallback_note,
        ) =
            selected.ok_or_else(|| {
                if let (Some(confirmed), Some((Some(failed), err))) =
                    (shared_scope.project_id, last_candidate_error.as_ref())
                {
                    if *failed == confirmed {
                        return Error::Validation(format!(
                            "Search in project {} failed ({}). The project exists, so this search was not widened to the workspace. Its index may be rebuilding: retry shortly or check project(action=\"index_status\").",
                            confirmed, err
                        ));
                    }
                }
                let base = "Project not found for current context. Call init(...) in this folder or pass a valid project_id explicitly.";
                if let Some(note) = shared_scope.note.as_deref() {
                    Error::Validation(format!("{} {}", note, base))
                } else {
                    Error::Validation(base.to_string())
                }
            })?;
        if explore_fell_back {
            mode_fallback_note = append_note(mode_fallback_note, EXPLORE_FALLBACK_NOTE);
        }
        ensure_search_query_echo(&mut result, &input.query);
        tag_api_rows(&mut result);
        normalize_count_index_trust(&mut result, base_params.output_format.as_deref());
        let checkout_scope_confirmed = if checkout_scope_requested {
            checkout_routing_scope.as_ref().is_some_and(|expected| {
                result.checkout_scope.as_ref().is_some_and(|actual| {
                    actual.matches(expected.installation_id, &expected.checkout_locator)
                })
            })
        } else {
            true
        };
        // Whether this checkout has changes the index may not hold; only then
        // can an unconfirmed checkout overlay change the answer.
        let local_changes_detected = sync_drift_note.is_some();
        // What says the answer may not hold this checkout's own edits: the
        // compact answer says it too, before its rows.
        let checkout_note = checkout_caveat(
            sync_drift_note.as_deref(),
            active_index_repair.complete,
            checkout_scope_confirmed,
        );
        if let Some(note) = sync_drift_note {
            mode_fallback_note = append_note(mode_fallback_note, &note);
        }
        if !checkout_scope_confirmed && local_changes_detected {
            mode_fallback_note = append_note(mode_fallback_note, CHECKOUT_UNCONFIRMED_NOTE);
        }

        let target_project_id = resolved_project_id.or(project_id);
        let local_project_root = read_local_project_root_for_project(target_project_id)
            .or_else(|| read_current_config_root_for_project(target_project_id));
        let allow_current_dir_fallback = target_project_id.is_none() && local_checkout_allowed;
        let mut resolved_project_meta_path: Option<String> = None;
        let mut resolved_project_name: Option<String> = None;
        let scoped_session_folder_path = scoped_session_folder_path(
            session_folder_path.as_deref(),
            resolved_folder_project_id,
            state.project_id,
            local_index_project_id,
            target_project_id,
            local_project_root.as_deref(),
        );
        let resolved_project_root = if let Some(project_id) = resolved_project_id {
            match self.client.get_project(project_id).await {
                Ok(project) => {
                    resolved_project_meta_path = project.path.clone();
                    resolved_project_name = Some(project.name.clone());
                    resolve_effective_folder_path(
                        scoped_session_folder_path,
                        cross_project_root(
                            scoped_session_folder_path,
                            local_project_root.as_deref(),
                            project.path.as_deref(),
                        ),
                        local_project_root.as_deref(),
                        allow_current_dir_fallback,
                    )
                }
                Err(err) => {
                    tracing::debug!(
                        project_id = %project_id,
                        error = %err,
                        "search: failed to load project root; falling back to session folder path"
                    );
                    resolve_effective_folder_path(
                        scoped_session_folder_path,
                        None,
                        local_project_root.as_deref(),
                        allow_current_dir_fallback,
                    )
                }
            }
        } else {
            resolve_effective_folder_path(
                scoped_session_folder_path,
                None,
                local_project_root.as_deref(),
                allow_current_dir_fallback,
            )
        };
        let mut folder_path = resolved_project_root;
        if folder_path.is_none() {
            folder_path = read_local_project_root_for_project(resolved_project_id.or(project_id));
            if folder_path.is_none() && target_project_id.is_none() && local_checkout_allowed {
                folder_path = current_dir_search_root();
            }
        }

        // Folder-pin reroute guard: when this checkout is pinned to a project
        // via `.contextstream/config.json` and scope fallback ended up serving
        // results from a different project, the reroute must be loud. A silent
        // reroute sends the agent chasing files that belong to another repo.
        let mut project_routing_warning = requested_explicit_project_id
            .filter(|requested| Some(*requested) != explicit_project_id)
            .map(|requested| {
                let resolved = resolved_project_id
                    .map(|id| format!("project_id={id}"))
                    .unwrap_or_else(|| "workspace-wide scope".to_string());
                format!(
                    "[SCOPE_MISMATCH] Requested project_id={requested} was not used. These results are from {resolved}. {} To search the requested project deliberately, pass its workspace_id and project_id together.",
                    shared_scope.note.as_deref().unwrap_or("The requested scope was replaced during resolution.")
                )
            });
        if project_routing_warning.is_none() && explicit_project_id.is_none() {
            if let Some(pinned_project_id) = resolved_folder_project_id {
                if resolved_project_id != Some(pinned_project_id) {
                    let resolved_label = resolved_project_id
                        .map(|id| format!("project_id {}", id))
                        .unwrap_or_else(|| "workspace-wide scope".to_string());
                    project_routing_warning = Some(format!(
                        "[PROJECT_ROUTING] This folder is pinned to project_id {} via .contextstream/config.json, but these results come from {} (the pinned project returned no usable results for this query). Treat cross-project hits with caution — file paths may not exist in this checkout. To force the pinned scope, pass project_id=\"{}\" explicitly; if the pin is stale, re-run init(folder_path=\"...\").",
                        pinned_project_id, resolved_label, pinned_project_id
                    ));
                }
            }
        }

        // A canonical project may have several machine/worktree overlays.
        // When the server's legacy root hint differs from this session's
        // checkout, refresh this overlay without replacing or distrusting the
        // others.
        let mut index_origin_note: Option<String> = None;
        if let (Some(meta_path), Some(local_folder)) = (
            resolved_project_meta_path.as_deref(),
            session_folder_path.as_deref(),
        ) {
            if !indexed_root_matches_local_folder(meta_path, local_folder) {
                let already_redirected_to_local_twin =
                    local_twin_redirect.as_ref().is_some_and(|r| {
                        r.target_project_id == resolved_project_id.unwrap_or(r.target_project_id)
                            && indexed_root_matches_local_folder(
                                &r.target_folder_path,
                                local_folder,
                            )
                    });
                if already_redirected_to_local_twin {
                    if let Some(redirect) = local_twin_redirect.as_ref() {
                        tracing::debug!(
                            source_project_id = %redirect.source_project_id,
                            target_project_id = %redirect.target_project_id,
                            indexed_root = %redirect.indexed_root,
                            target_folder = %redirect.target_folder_path,
                            "suppressing INDEX_SCOPE warning after local-twin redirect"
                        );
                    }
                } else if !mcp_client::local_folder_exists(Path::new(local_folder)) {
                    // Hosted MCP cannot read the path, but it can request the
                    // exact registered checkout's managed sync bridge.
                    index_origin_note = self.index_keeper.maybe_trigger_scope_repair_reingest(
                        workspace_id,
                        resolved_project_id,
                        Some(local_folder),
                        meta_path,
                    );
                } else {
                    let repair_note = if can_auto_repair_index_root_mismatch(
                        meta_path,
                        local_folder,
                        resolved_project_name.as_deref(),
                        resolved_project_id,
                        resolved_folder_project_id,
                        local_index_project_id,
                    ) {
                        self.index_keeper.maybe_trigger_scope_repair_reingest(
                            workspace_id,
                            resolved_project_id,
                            Some(local_folder),
                            meta_path,
                        )
                    } else {
                        None
                    };

                    if let Some(note) = repair_note {
                        index_origin_note = Some(note);
                    } else if should_emit_index_scope_warning(
                        resolved_project_id,
                        meta_path,
                        local_folder,
                    ) {
                        let project_label = resolved_project_name
                            .as_deref()
                            .map(|name| format!(" (project `{}`)", name))
                            .unwrap_or_default();
                        index_origin_note = Some(format!(
                            "[INDEX_CHECKOUT] Canonical results currently include checkout data rooted at `{}`{}; the active checkout is `{}`. Refreshing this checkout overlay without replacing other machines or worktrees — current results remain usable.",
                            meta_path, project_label, local_folder
                        ));
                    } else {
                        tracing::debug!(
                            project_id = ?resolved_project_id,
                            indexed_root = %meta_path,
                            local_folder = %local_folder,
                            "suppressing repeated INDEX_SCOPE warning"
                        );
                    }
                }
            }
        }

        // The index of a project that follows its remote branch is kept at the
        // remote head by the server (API migration 854): where other machines'
        // checkouts were rooted, possibly on hosts that no longer exist, is not
        // something to tell the agent.
        if result
            .index_trust
            .as_ref()
            .and_then(|trust| trust.canonical.as_ref())
            .is_some_and(|canonical| canonical.is_server_maintained())
        {
            index_origin_note = None;
        }

        if let Some(note) = team_scope_note.take() {
            mode_fallback_note = append_note(mode_fallback_note, &note);
        }
        if let Some(note) = exhaustive_scope_note.take() {
            mode_fallback_note = append_note(mode_fallback_note, &note);
        }
        if let Some(note) = shared_scope.note.as_deref() {
            mode_fallback_note = append_note(mode_fallback_note, note);
        }
        // Exhaustive and refactor rows are the index's answer: from here to
        // the finished answer no step changes a line row's path, adds, drops
        // or reorders one, or changes the total (see the module doc).
        // Explore owns its ranking, including ties, zero scores and repeated
        // paths. Apply the same row-preserving path handling to its pages.
        let line_rows = matches!(executed_mode, SearchMode::Exhaustive | SearchMode::Refactor);
        let keep_api_rows = server_answer || line_rows;
        let include_memory = base_params.include_memory.unwrap_or(false);
        if !include_memory && !result.results.is_empty() {
            let before = result.results.len();
            result.results.retain(|item| !is_memory_result(item));
            let removed = before.saturating_sub(result.results.len());
            if removed > 0 {
                // A memory row is no line: the lines' total stays the API's.
                if !line_rows {
                    result.total = Some(result.results.len() as i64);
                }
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    &format!(
                        "Suppressed {} memory-only result(s); set include_memory=true to include memory context in search output.",
                        removed
                    ),
                );
            }
        }
        // Exhaustive and refactor rows are the index's answer: a path that
        // looks like build output (`src/build/mod.rs`) is not taken out.
        let removed = if keep_api_rows {
            0
        } else {
            suppress_artifact_rows(
                &mut result,
                requested_mode,
                &input.query,
                folder_path.as_deref().map(Path::new),
            )
        };
        if removed > 0 {
            mode_fallback_note = append_note(
                mode_fallback_note,
                &format!(
                    "Suppressed {} build/artifact path result(s) (e.g. `.next`, sourcemaps).",
                    removed
                ),
            );
        }
        // Display ranked paths relative to the repo in every format, even
        // when the server gave an internal storage path. A line row always
        // keeps the index's path.
        if !line_rows {
            for item in &mut result.results {
                if let Some(ref fp) = item.file_path {
                    let canonical = crate::domains::scope::canonicalize_repo_path(fp);
                    if canonical != *fp {
                        item.file_path = Some(canonical);
                    }
                }
            }
        }
        if !keep_api_rows {
            // Clamp before any row is folded: the last-page test compares the
            // rows the server sent with the limit asked for.
            crate::domains::scope::clamp_total_to_final_page(
                &mut result,
                resolved_limit,
                resolved_offset,
            );
            crate::domains::scope::reconcile_total_with_rows(&mut result, resolved_offset);
            let dedup_count = crate::domains::scope::deduplicate_results(&mut result);
            let file_level_folds = crate::domains::scope::fold_file_level_twins(&mut result);
            if file_level_folds > 0 {
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    &format!(
                        "Folded {} file-level row(s) into a chunk row of the same file.",
                        file_level_folds
                    ),
                );
            }
            if dedup_count > 0 {
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    &format!(
                        "Collapsed {} duplicate result(s) from mirror prefixes.",
                        dedup_count
                    ),
                );
            }
            let path_dedup_count = crate::domains::scope::deduplicate_paths(&mut result);
            if path_dedup_count > 0 {
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    &format!(
                        "Collapsed {} duplicate path(s) from mirror prefixes.",
                        path_dedup_count
                    ),
                );
            }
        }

        // Absolute path resolution for paths/minimal output (requirement #4)
        if let Some(ref fp) = folder_path {
            let output_fmt = base_params
                .output_format
                .as_deref()
                .unwrap_or("full")
                .to_lowercase();
            if output_fmt == "paths" || output_fmt == "minimal" || !result.paths.is_empty() {
                // Exhaustive and refactor rows keep every row and the total,
                // and a path names the index's own file. On the hosted
                // server the folder is the client's: the index's path is
                // joined to it as it is, and the server's disk is never read.
                // A process that may read the folder joins a path only in the
                // searched project's checkout (the folder is that project's
                // root) and only where the joined path is a file.
                let dropped = if keep_api_rows {
                    let searched = resolved_project_id.map(|id| id.to_string());
                    // The hosted server joins to the client's folder and reads
                    // nothing; a local process joins to the searched project's
                    // indexed root, found from the session's folder, or to
                    // nothing when that root is not known.
                    let root = if local_files_allowed {
                        resolved_project_id
                            .zip(session_folder_path.as_deref())
                            .and_then(|(project, folder)| {
                                indexed_checkout_root(
                                    Path::new(folder),
                                    state.workspace_id,
                                    project,
                                )
                            })
                            .map(|root| root.to_string_lossy().into_owned())
                    } else {
                        Some(fp.clone())
                    };
                    if let Some(root) = root {
                        crate::domains::scope::resolve_search_paths_keeping_rows(
                            &mut result,
                            &root,
                            searched.as_deref(),
                            local_files_allowed,
                        );
                    }
                    Vec::new()
                } else {
                    crate::domains::scope::resolve_search_paths(&mut result, fp)
                };
                if !dropped.is_empty() {
                    mode_fallback_note = append_note(
                        mode_fallback_note,
                        &format!(
                            "Dropped {} unresolvable path(s) from output.",
                            dropped.len()
                        ),
                    );
                }
            }
        }

        // Scope reliability diagnostics (requirement #6)
        let scope_diag = crate::domains::scope::extract_scope_diagnostics(&result);
        let scope_invalid = !result.scope_is_valid();

        if explicit_scope_had_no_results && resolved_candidate_index > 0 {
            mode_fallback_note = append_note(
                mode_fallback_note,
                "Explicit project_id returned no results; retried folder/local project mapping.",
            );
        }
        if resolved_project_id.is_none() && resolved_candidate_index > 0 {
            mode_fallback_note = append_note(
                mode_fallback_note,
                "Project-scoped search returned no results; retried workspace-wide scope.",
            );
        }
        if requested_mode == SearchMode::Team && resolved_candidate_index > 0 {
            if let Some(id) = resolved_project_id {
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    &format!(
                        "Cross-project fallback matched in workspace project `{}` after checking the primary project scope.",
                        id
                    ),
                );
            } else {
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    "Cross-project fallback matched only in workspace-wide scope after checking project scopes.",
                );
            }
        }

        if explicit_project_id.is_none() && folder_path.is_some() {
            let project_changed = resolved_project_id != project_id;
            let workspace_changed = workspace_id != state.workspace_id;
            if project_changed || workspace_changed {
                self.session
                    .update_scope(
                        workspace_id,
                        resolved_project_id.or(project_id),
                        folder_path.clone(),
                    )
                    .await;
            }
        }
        if let (Some(local_project_id), Some(path)) =
            (local_index_project_id, folder_path.as_deref())
        {
            if resolved_project_id != Some(local_project_id) {
                let resolved_scope = resolved_project_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "workspace-wide scope".to_string());
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    &local_mapping_mismatch_note(local_project_id, &resolved_scope, path),
                );
            }
        }

        let local_path_probe = if local_files_allowed {
            resolve_local_path_probe(&input.query, folder_path.as_deref())
        } else {
            None
        };
        let local_index_entry = folder_path
            .as_deref()
            .filter(|_| local_files_allowed)
            .and_then(read_local_index_entry);
        let local_project_id_for_trust = local_index_entry
            .as_ref()
            .and_then(|entry| entry.project_id)
            .or(local_index_project_id);
        let local_indexed_at_known = local_index_entry
            .as_ref()
            .and_then(|entry| entry.indexed_at)
            .is_some();
        let search_api_index_hint = checkout_scope_confirmed
            .then(|| {
                extract_api_index_hint(&result, folder_path.as_deref(), local_path_probe.as_ref())
            })
            .flatten();
        let status_api_index_hint = if let Some(project_id) = resolved_project_id {
            if let Some(status) = self
                .client
                .cached_project_index_status_for_checkout(project_id, folder_path.as_deref())
            {
                if ContextStreamClient::project_index_status_is_checkout_scoped(&status)
                    && !ContextStreamClient::project_index_status_matches_checkout(&status)
                {
                    None
                } else {
                    extract_project_status_index_hint(
                        &status,
                        folder_path.as_deref(),
                        local_path_probe.as_ref(),
                    )
                }
            } else if search_api_index_hint.is_some() {
                // The search response already attests an active index state or
                // generation. Do not let an incidental freshness lookup gate
                // results: production status outliers have exceeded 10s while
                // the authoritative search itself completed in <100ms.
                None
            } else {
                self.client
                    .project_index_status_cached_for_checkout(project_id, folder_path.as_deref())
                    .await
                    .ok()
                    .and_then(|status| {
                        if ContextStreamClient::project_index_status_is_checkout_scoped(&status)
                            && !ContextStreamClient::project_index_status_matches_checkout(&status)
                        {
                            None
                        } else {
                            extract_project_status_index_hint(
                                &status,
                                folder_path.as_deref(),
                                local_path_probe.as_ref(),
                            )
                        }
                    })
            }
        } else {
            None
        };
        let api_index_hint = merge_api_index_hints(search_api_index_hint, status_api_index_hint);
        if local_index_entry.is_none() {
            if let (Some(path), Some(project_id), Some(api_hint)) = (
                folder_path.as_deref(),
                resolved_project_id,
                api_index_hint.as_ref(),
            ) {
                if api_hint.indicates_ready {
                    if let Some(indexed_at) = api_hint.indexed_at.as_ref() {
                        // Best-effort local self-heal to keep MCP freshness
                        // checks aligned with API state. Preserve the API's
                        // ingest timestamp; writing "now" would hide stale
                        // committed generations from future local checks.
                        ContextStreamClient::write_index_status_at(
                            path,
                            project_id,
                            indexed_at.to_owned(),
                        );
                    } else {
                        tracing::debug!(
                            "Skipping local index cache backfill: API reported ready without an ingest timestamp"
                        );
                    }
                }
            }
        }
        let index_health = build_index_health(
            folder_path.as_deref(),
            resolved_project_id,
            local_path_probe.as_ref(),
            local_index_entry.clone(),
            api_index_hint,
            &activity_file_hints,
        );
        harmonize_project_index_state(&mut result, index_health.as_ref());
        let dirty_file_hints = activity_file_hints.clone();
        // Exhaustive rows describe the committed index, including all matching
        // lines and pagination. Local overlays must not rewrite that evidence
        // or append a second representation of the same hit.
        // Exhaustive and refactor rows are the index's answer (the literal
        // scan's lines, the refactor lane's usages): no local step rewrites,
        // moves, prunes, re-sorts or adds to them, in any format. The rows
        // this flag guards are the ranked ones.
        // Whether the first answer was the server's literal scan: the local
        // twin removal after an escalation keys on it, as it always has.
        let first_answer_literal_scan = server_literal_page(&result, executed_mode);
        let literal_page = first_answer_literal_scan || line_rows;
        let parallel_local_handle = if keep_api_rows {
            if let Some(handle) = parallel_local_handle {
                handle.abort();
            }
            None
        } else {
            parallel_local_handle
        };

        // Prune results for files deleted or ignored in the local working tree before
        // computing no_hits, so a drifted index never silently serves hits for
        // files that no longer exist. Guarded to local directories only, and
        // to a project search: a workspace-wide search's rows are other
        // projects' files, not this folder's (#284).
        if !scope_invalid && local_files_allowed && !keep_api_rows && target_project_id.is_some() {
            if let Some(ref fp) = folder_path {
                let folder = Path::new(fp);
                if folder.is_dir() {
                    let pruned_deleted = prune_deleted_file_results(&mut result, folder);
                    if pruned_deleted > 0 {
                        mode_fallback_note = append_note(
                            mode_fallback_note,
                            &format!(
                                "Removed {} result(s) for files deleted or excluded by local ingest rules; re-index to fully refresh the index.",
                                pruned_deleted
                            ),
                        );
                    }
                }
            }
        }

        if !server_answer {
            drop_zero_score_rows(&mut result, executed_mode);
        }
        if count_only_output && search_answer_is_strict(&input) {
            strict_count_response(&mut result);
        }
        let no_hits = result.total.unwrap_or(result.results.len() as i64) == 0;
        let stale_reingest_note = if !no_hits {
            if let Some(ref health) = index_health {
                self.index_keeper.maybe_trigger_stale_reingest(
                    workspace_id,
                    resolved_project_id,
                    folder_path.as_deref(),
                    health.freshness,
                    health.drift_detected,
                    health.scope_match,
                )
            } else {
                None
            }
        } else {
            None
        };
        let compact_without_rows = result.results.is_empty() && result.total.unwrap_or(0) > 0;
        let scope_fallback_applied = resolved_candidate_index > 0;
        let has_file_type_filter = input
            .file_types
            .as_ref()
            .map(|types| !types.is_empty())
            .unwrap_or(false);
        let wants_row_details = input.include_content.unwrap_or(false)
            || resolved_context_lines.unwrap_or(0) > 0
            || has_file_type_filter;
        let should_recover_compact_rows = compact_without_rows && wants_row_details;

        if !scope_invalid && no_hits {
            if let Some(note) = maybe_trigger_targeted_reingest(
                &self.client,
                workspace_id,
                resolved_project_id,
                folder_path.as_deref(),
                local_path_probe.as_ref(),
                index_health.as_ref(),
            ) {
                mode_fallback_note = append_note(mode_fallback_note, &note);
            }
        }

        let mut local_enrichment_count_total = 0usize;
        let mut local_enrichment_diagnostic: Option<LocalEnrichDiagnostic> = None;
        // Local filesystem enrichment: supplement API results with live filesystem scanning.
        // Apply only when scope is stable and the query shape is likely to benefit.
        if !scope_invalid && local_files_allowed && !keep_api_rows {
            if let Some(ref fp) = folder_path {
                let folder = PathBuf::from(fp);
                let existing_paths: HashSet<String> = result
                    .results
                    .iter()
                    .filter_map(|r| r.file_path.clone())
                    .collect();
                let file_type_filter = normalize_file_type_filter(input.file_types.as_deref());
                let context_lines = resolved_context_lines.unwrap_or(0) as usize;
                let content_max_chars = resolved_content_max_chars.max(50) as usize;
                let mut local_enrichment_count = 0usize;

                let refreshed_count = refresh_indexed_result_snippets_from_local_files(
                    &mut result,
                    &folder,
                    &input.query,
                    context_lines,
                    content_max_chars,
                );
                if refreshed_count > 0 {
                    mode_fallback_note = append_note(
                        mode_fallback_note,
                        &format!(
                            "Refreshed {} indexed result snippet(s) from the local working tree.",
                            refreshed_count
                        ),
                    );
                }

                let normalized_enrich_query = normalized_symbol_retry_query(&input.query);
                let exact_identifier_or_symbol_query =
                    is_identifier_query(&normalized_enrich_query)
                        || looks_like_symbol_anchor_query(&input.query);
                let should_enrich = should_apply_local_enrichment(
                    executed_mode,
                    &input.query,
                    no_hits,
                    should_recover_compact_rows,
                    scope_invalid,
                    scope_fallback_applied,
                ) || exact_identifier_or_symbol_query;

                // When the parallel identifier pre-fetch is already in flight
                // and would cover the same local_keyword_enrich call, skip the
                // sequential enrichment to avoid duplicate work.
                //
                // Exact identifier/symbol queries intentionally still run the
                // resolved-folder enrichment here: the pre-fetch only knows
                // the initial session folder, while this path has the final
                // project root. The extra ripgrep call is bounded and keeps
                // fresh local symbols from being buried under stale API hits.
                let parallel_covers_enrich = parallel_local_handle.is_some()
                    && !exact_identifier_or_symbol_query
                    && !matches!(executed_mode, SearchMode::Pattern);

                if should_enrich && !parallel_covers_enrich {
                    let query_for_enrich = input.query.clone();
                    let mode_for_enrich = executed_mode;
                    let file_type_filter_for_enrich = file_type_filter.clone();
                    let enrich_result = tokio::time::timeout(
                        LOCAL_ENRICH_TIMEOUT,
                        tokio::task::spawn_blocking(move || {
                            if mode_for_enrich == SearchMode::Pattern {
                                if is_glob_like(&query_for_enrich) {
                                    LocalEnrichOutcome::from_results(local_glob_enrich(
                                        &folder,
                                        &query_for_enrich,
                                        &existing_paths,
                                    ))
                                } else {
                                    LocalEnrichOutcome::from_results(local_path_enrich(
                                        &folder,
                                        &query_for_enrich,
                                        &existing_paths,
                                    ))
                                }
                            } else {
                                local_keyword_enrich_checked(
                                    &folder,
                                    &query_for_enrich,
                                    &existing_paths,
                                    file_type_filter_for_enrich.as_ref(),
                                    context_lines,
                                    content_max_chars,
                                    exact_identifier_or_symbol_query,
                                )
                            }
                        }),
                    )
                    .await;

                    if let Ok(Ok(mut local_outcome)) = enrich_result {
                        if local_enrichment_diagnostic.is_none() {
                            local_enrichment_diagnostic = local_outcome.diagnostic.take();
                        }
                        let local_results = local_outcome.results;
                        if !local_results.is_empty() {
                            let count = local_results.len();
                            local_enrichment_count = count;
                            local_enrichment_count_total += count;
                            push_fallback_stage(
                                &mut fallback_stages,
                                "local_enrichment".to_string(),
                            );
                            result.results.extend(local_results);
                            result.total = Some(result.total.unwrap_or(0) + count as i64);
                            mode_fallback_note = append_note(
                                mode_fallback_note,
                                &format!("Enriched with {} local file(s) not yet in index.", count),
                            );
                        }
                    }
                }

                if should_recover_compact_rows && local_enrichment_count > 0 {
                    mode_fallback_note = append_note(
                        mode_fallback_note,
                        "Server returned compact rows for a detail-oriented query; supplemented with local filesystem snippets.",
                    );
                    if has_file_type_filter {
                        // Compact count responses can bypass server-side row filtering.
                        // When file type filters are requested, trust concrete rows.
                        result.total = Some(result.results.len() as i64);
                        result.has_more = None;
                        result.next_offset = None;
                    }
                }
            }
        }

        // Merge parallel local results from the identifier pre-fetch if available.
        if let Some(handle) = parallel_local_handle {
            if let Ok(Ok(parallel_outcome)) =
                tokio::time::timeout(LOCAL_ENRICH_TIMEOUT, handle).await
            {
                let LocalEnrichOutcome {
                    results: parallel_results,
                    diagnostic,
                } = parallel_outcome;
                if local_enrichment_diagnostic.is_none() {
                    local_enrichment_diagnostic = diagnostic;
                }
                if !parallel_results.is_empty() {
                    let existing: HashSet<String> = result
                        .results
                        .iter()
                        .filter_map(|r| r.file_path.clone())
                        .collect();
                    let mut added = 0usize;
                    for local_result in parallel_results {
                        if let Some(ref fp) = local_result.file_path {
                            if !existing.contains(fp) {
                                result.results.push(local_result);
                                added += 1;
                            }
                        }
                    }
                    if added > 0 {
                        local_enrichment_count_total += added;
                        result.total = Some(result.total.unwrap_or(0) + added as i64);
                        mode_fallback_note = append_note(
                            mode_fallback_note,
                            &format!(
                                "Merged {} parallel local result(s) for identifier query.",
                                added
                            ),
                        );
                    }
                }
            }
        }

        let api_order_kept = keeps_api_order(executed_mode, &input.query);
        if keep_api_rows {
            // nothing to rerank
        } else if api_order_kept {
            // The API's order, with the rows it labels exact first when its
            // literal check found the whole query in the code.
            if whole_query_found_literally(&input.query, &result)
                && lead_with_exact_rows(&mut result)
            {
                push_fallback_stage(&mut fallback_stages, "exact_rows_first".to_string());
            }
        } else if let Some(note) = apply_symbol_anchor_rerank(
            &mut result,
            &input.query,
            folder_path.as_deref().map(Path::new),
        ) {
            push_fallback_stage(&mut fallback_stages, "symbol_anchor_rerank".to_string());
            mode_fallback_note = append_note(mode_fallback_note, &note);
        }

        if supports_token_fusion(executed_mode) && !keep_api_rows && !api_order_kept {
            if let Some(note) = apply_post_rank_fusion(&mut result, &input.query) {
                push_fallback_stage(&mut fallback_stages, "post_rank_fusion".to_string());
                mode_fallback_note = append_note(mode_fallback_note, &note);
            }
        }

        // Keyword term verification: demote results that don't actually contain
        // any of the query's tokens. BM25 sparse-vector search can produce false
        // positives when the index is stale or tokenization splits terms differently.
        let mut token_demotions = 0usize;
        if supports_token_fusion(executed_mode)
            && !result.results.is_empty()
            && !keep_api_rows
            && !api_order_kept
        {
            let demoted = demote_keyword_false_positives(&mut result, &input.query);
            if demoted > 0 {
                token_demotions = demoted;
                push_fallback_stage(&mut fallback_stages, "token_demotion".to_string());
                mode_fallback_note = append_note(
                    mode_fallback_note,
                    &format!(
                        "Demoted {} result(s) that did not contain query terms after token verification.",
                        token_demotions
                    ),
                );
            }
        }

        // The headline counts the rows it shows: a total its own page
        // contradicts is corrected to the rows. A line-row answer's total is
        // the API's.
        if !literal_page {
            crate::domains::scope::reconcile_total_with_rows(&mut result, resolved_offset);
        }

        // Recalculate no_hits after local enrichment
        let mut no_hits = result.total.unwrap_or(result.results.len() as i64) == 0;

        // Phase 5: Final ripgrep safety-net. When every API and enrichment path
        // yielded zero results and we have a folder path, run one last ripgrep
        // scan so we never return empty when Grep would have found something.
        if no_hits
            && !scope_invalid
            && local_files_allowed
            && !keep_api_rows
            && is_local_keyword_enrichment_query(&input.query)
        {
            if let Some(ref fp) = folder_path {
                let folder = PathBuf::from(fp);
                let query_for_last = input.query.clone();
                let file_type_filter_last = normalize_file_type_filter(input.file_types.as_deref());
                let ctx_lines = resolved_context_lines.unwrap_or(0) as usize;
                let max_chars = resolved_content_max_chars.max(50) as usize;
                let last_resort = tokio::time::timeout(
                    LOCAL_ENRICH_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        local_keyword_enrich_checked(
                            &folder,
                            &query_for_last,
                            &HashSet::new(),
                            file_type_filter_last.as_ref(),
                            ctx_lines,
                            max_chars,
                            false,
                        )
                    }),
                )
                .await;

                if let Ok(Ok(mut last_outcome)) = last_resort {
                    if local_enrichment_diagnostic.is_none() {
                        local_enrichment_diagnostic = last_outcome.diagnostic.take();
                    }
                    let last_results = last_outcome.results;
                    if !last_results.is_empty() {
                        let count = last_results.len();
                        push_fallback_stage(
                            &mut fallback_stages,
                            "last_resort_ripgrep".to_string(),
                        );
                        result.results.extend(last_results);
                        result.total = Some(count as i64);
                        no_hits = false;
                        mode_fallback_note = append_note(
                            mode_fallback_note,
                            &format!(
                                "All API searches returned empty; last-resort local ripgrep found {} result(s).",
                                count
                            ),
                        );
                    }
                }
            }
        }

        // Mode escalation: when the primary mode returned 0 results, automatically
        // retry with progressively broader modes before giving up. This prevents
        // the AI from seeing "0 results" and falling back to local tools.
        if should_run_broad_mode_escalation(no_hits, scope_invalid, allow_broad_fallbacks) {
            let escalation_modes: Vec<SearchMode> = match executed_mode {
                SearchMode::Semantic => vec![SearchMode::Hybrid, SearchMode::Keyword],
                SearchMode::Hybrid => vec![SearchMode::Keyword],
                SearchMode::Keyword => vec![SearchMode::Hybrid],
                SearchMode::Pattern => vec![SearchMode::Keyword, SearchMode::Hybrid],
                SearchMode::Exhaustive => vec![SearchMode::Keyword, SearchMode::Hybrid],
                _ => vec![],
            };

            for escalation_mode in escalation_modes
                .into_iter()
                .take(MAX_MODE_ESCALATION_ATTEMPTS)
            {
                let mut retry_params = base_params.clone();
                retry_params.project_id = resolved_project_id;

                match run_search_for_mode(
                    &self.client,
                    escalation_mode,
                    retry_params,
                    &input.query,
                    None,
                    false,
                )
                .await
                {
                    Ok((retry_result, retry_executed_mode, _)) => {
                        push_fallback_stage(
                            &mut fallback_stages,
                            format!("escalation:{}", retry_executed_mode.as_str()),
                        );
                        let retry_has_hits =
                            !retry_result.results.is_empty() || retry_result.total.unwrap_or(0) > 0;
                        if retry_has_hits {
                            result = retry_result;
                            tag_api_rows(&mut result);
                            executed_mode = retry_executed_mode;
                            no_hits = false;
                            mode_fallback_note = append_note(
                                mode_fallback_note,
                                &format!(
                                    "Primary {} search returned empty; escalated to {} which found results.",
                                    requested_mode.as_str(),
                                    retry_executed_mode.as_str(),
                                ),
                            );
                            break;
                        }
                    }
                    Err(_) => continue,
                }
            }
        }

        let docs_fallback =
            if !server_answer && !scope_invalid && no_hits && is_doc_lookup_query(&input.query) {
                find_docs_fallback(
                    &self.client,
                    workspace_id,
                    &candidate_project_ids,
                    &input.query,
                    input.limit,
                )
                .await
            } else {
                None
            };

        // Skills enrichment: keep this explicit and high-signal. We only fetch
        // skills when the user query appears to ask for a reusable workflow.
        let skill_query_intent = is_skill_query(&input.query);
        let adaptive_skill_threshold = skill_score_threshold(&input.query);
        let skills_enrichment_reason = if skill_query_intent {
            "query asks for reusable workflow/skill guidance"
        } else {
            "query does not ask for reusable workflow/skill guidance"
        };
        let mut matched_skills_before_threshold = 0usize;
        let matched_skills = if skill_query_intent {
            match self
                .client
                .match_skills(workspace_id.unwrap_or_default(), &input.query, Some(3))
                .await
            {
                Ok(val) => {
                    let raw_matches = val.as_array().cloned().unwrap_or_default();
                    matched_skills_before_threshold = raw_matches.len();
                    raw_matches
                        .into_iter()
                        .filter(|skill| {
                            skill
                                .get("score")
                                .or_else(|| skill.get("confidence"))
                                .or_else(|| skill.get("relevance"))
                                .and_then(|value| value.as_f64())
                                .map(|score| score >= adaptive_skill_threshold)
                                .unwrap_or(true)
                        })
                        .collect()
                }
                Err(_) => vec![],
            }
        } else {
            vec![]
        };

        // Graph and prewarmed project-map intelligence are independent
        // enrichments. Run them concurrently so broad searches pay at most
        // the slower enrichment, not their sum. Exact/count paths skip the
        // map entirely because they cannot use a route hint.
        let graph_enrichment = async {
            if !should_fetch_graph_enrichment(&input.query, count_only_output, no_hits) {
                return None;
            }
            match tokio::time::timeout(
                GRAPH_ENRICHMENT_TIMEOUT,
                try_graph_enrichment(&self.client, &result, resolved_project_id),
            )
            .await
            {
                Ok(context) => context,
                Err(_) => {
                    tracing::debug!(
                        timeout_ms = GRAPH_ENRICHMENT_TIMEOUT.as_millis() as u64,
                        "search graph enrichment timed out; returning search results without graph context"
                    );
                    None
                }
            }
        };
        let project_map_enrichment = async {
            if !should_fetch_project_map_route_hint(
                &input.query,
                base_params.output_format.as_deref(),
                &result,
            ) {
                return None;
            }
            fetch_project_map_route_hint(
                &self.client,
                project_id.or(resolved_project_id),
                &input.query,
            )
        };
        let enrichment_started = Instant::now();
        let (graph_context, project_map_route) =
            tokio::join!(graph_enrichment, project_map_enrichment);
        record_stage_ms("enrichment_ms", enrichment_started.elapsed());
        let readable_session_folder = session_folder_path
            .as_deref()
            .filter(|folder| mcp_client::local_folder_exists(Path::new(folder)));
        let local_enrichment_warning = local_enrichment_unavailable_warning_for_response(
            &input.query,
            &result,
            local_enrichment_diagnostic.as_ref(),
            readable_session_folder,
        );
        if local_enrichment_warning.is_some() {
            push_fallback_stage(
                &mut fallback_stages,
                "local_enrichment_unavailable".to_string(),
            );
        }

        // An escalation can end in exhaustive or refactor rows (keyword's
        // quoted-literal and symbol fallbacks): those are the index's answer
        // too, whatever mode the search started in.
        let line_rows = matches!(executed_mode, SearchMode::Exhaustive | SearchMode::Refactor);
        if local_files_allowed && !server_answer && !first_answer_literal_scan && !line_rows {
            if let Some(folder) = folder_path.as_deref() {
                deduplicate_local_result_locations(&mut result, Path::new(folder));
            }
        }

        let requested_paths_output = input
            .output_format
            .as_deref()
            .map(|fmt| fmt.eq_ignore_ascii_case("paths"))
            .unwrap_or(false);
        // Whether the API answered with paths (it paged the request by file)
        // or the tool takes them from rows.
        let api_sent_paths = !result.paths.is_empty();
        // A line-row answer the API sent as paths although the caller named
        // no format is a paths answer too, counted in files: the API's
        // refactor lane answers its default (`full`) without content with the
        // files of its page, whose total and next offset count usage lines.
        let requested_paths_output = requested_paths_output
            || (line_rows && api_sent_paths && input.output_format.is_none());
        if requested_paths_output {
            if line_rows {
                line_rows_paths_output(&mut result);
            } else {
                normalize_paths_output(&mut result);
            }
        }

        // Hard row cap: never render more rows than the resolved limit,
        // regardless of mode. Exhaustive/refactor endpoints can return
        // hundreds of rows (server-bounded at 300); without this cap a single
        // search can blow harness tool-result token limits. Runs LAST — after
        // dedup, local ripgrep enrichment, and mode-escalation retries — so no
        // later stage can re-inflate the payload. The true pre-cap total is
        // preserved in `result.total`, and the note is stored separately from
        // `mode_fallback_note` because it must render even in concise mode.
        let mut output_budget_note: Option<String> = None;
        let display_row_cap = resolved_limit.unwrap_or(100).clamp(1, 100) as usize;
        let server_row_count = result.results.len();
        if server_row_count > display_row_cap {
            result.results.truncate(display_row_cap);
            if result.total.unwrap_or(0) < server_row_count as i64 {
                result.total = Some(server_row_count as i64);
            }
            let next_offset = resolved_offset.unwrap_or(0).max(0) as usize + display_row_cap;
            output_budget_note = Some(format!(
                "[OUTPUT_BUDGET] Server returned {} result(s); showing the first {}. Paginate with offset={} (limit={}), or narrow the query/file_types.",
                server_row_count, display_row_cap, next_offset, display_row_cap
            ));
        }
        let server_path_count = result.paths.len();
        if server_path_count > display_row_cap {
            result.paths.truncate(display_row_cap);
            let next_offset = resolved_offset.unwrap_or(0).max(0) as usize + display_row_cap;
            output_budget_note = Some(match output_budget_note.take() {
                Some(existing) => format!(
                    "{} Path list also truncated to {}.",
                    existing, display_row_cap
                ),
                None => format!(
                    "[OUTPUT_BUDGET] Server returned {} path(s); showing the first {}. Paginate with offset={} (limit={}), or narrow the query/file_types.",
                    server_path_count, display_row_cap, next_offset, display_row_cap
                ),
            });
        }

        // A search that left the project the session resolved (#180) says so
        // in the text, even in concise mode, and labels every row that is not
        // from that project.
        let scope_widened_notice =
            widened_scope_notice(project_id, resolved_project_id, requested_mode).or_else(|| {
                unlinked_folder_notice(local_files_allowed, project_id, resolved_project_id)
                    .or_else(|| {
                        hosted_no_project_notice(
                            local_files_allowed,
                            project_id,
                            resolved_project_id,
                            requested_mode == SearchMode::Team || names_other_workspace,
                        )
                    })
                    .map(str::to_string)
            });
        let widened_row_label = |item: &mcp_types::api::SearchResult| {
            scope_widened_notice
                .as_ref()
                .and_then(|_| widened_scope_row_label(item, project_id))
        };

        // Format results matching TypeScript output format
        let mut text = String::new();
        let total = result.total.unwrap_or(result.results.len() as i64);
        let concise_text = concise_tool_text_enabled();
        let index_trust_diagnostics = build_mcp_index_trust_diagnostics(
            &result,
            resolved_project_id,
            local_project_id_for_trust,
            local_git_repository.clone(),
            local_git_branch.clone(),
            local_git_commit_sha.clone(),
            local_indexed_at_known,
            local_git_worktree_dirty,
            index_health.as_ref(),
        );
        let index_trust_warning = index_trust_diagnostics
            .as_ref()
            .and_then(format_index_trust_mismatch);
        let literal_banner = literal_match_banner(&result);
        // The compact answer: results first when nothing is abnormal. What
        // changes how far the rows can be trusted (a warning about the scope,
        // the index, the budget, a literal scan that is not the whole story)
        // stays before them, so a cut for size takes rows first.
        let strict_answer = search_answer_is_strict(&input);
        // The format the compact answer is shaped for, also when the caller
        // named none: the one the structured half is given (`StrictAnswer`).
        let strict_format: Option<String> = input
            .output_format
            .clone()
            .or_else(|| requested_paths_output.then(|| "paths".to_string()))
            .or_else(|| {
                base_params
                    .output_format
                    .clone()
                    .filter(|_| !exact_line_rows)
            });
        // `minimal` and `paths`: places only, said strictly.
        let places_answer = strict_answer && format_is_places(strict_format.as_deref());
        // Every exhaustive and refactor answer is a line-row answer, whatever
        // format was asked and however it came about; it goes through
        // `settle_line_rows` before either half is built.
        let exact_line_rows_text =
            matches!(executed_mode, SearchMode::Exhaustive | SearchMode::Refactor);
        // A compact answer of lines: its literal account and a miss are said
        // as a places answer says them.
        let line_answer = strict_answer && exact_line_rows_text;
        // A compact answer whose text holds all of it (places, a count, or
        // lines) goes out as its text alone: clients that hand the model the
        // structured part whenever there is one then hand it the text.
        let text_only_answer =
            strict_answer && (places_answer || count_only_output || exact_line_rows_text);
        // A ranked places or count answer's header names no query: the call
        // that asked holds it. (An exhaustive, refactor or pattern answer's
        // count sentence keeps it: its first line is also where its rest is
        // said.)
        let header_query: &str = if strict_answer && (places_answer || count_only_output) {
            ""
        } else {
            &input.query
        };
        // Whether an exhaustive answer is complete for this checkout as it
        // is now: said on its literal line, so a caller knows whether to
        // check again.
        // This checkout's state, read now (never the older cached status a
        // search's drift check may use): what an exhaustive answer says of
        // the checkout, and whether a clean one drops the unconfirmed note.
        let indexed_commit = result.index_trust.as_ref().and_then(indexed_commit_of);
        let service_confirmed = checkout_scope_requested && checkout_scope_confirmed;
        let checkout_state =
            if strict_answer && local_files_allowed && executed_mode == SearchMode::Exhaustive {
                Some(checkout_state_now(folder_path.clone(), indexed_commit.clone()).await)
            } else {
                None
            };
        // A session with no checkout gets no clause about one.
        let currency = (executed_mode == SearchMode::Exhaustive
            && checkout_clause_applies(folder_path.is_some(), service_confirmed))
        .then(|| {
            let (clean, head_matches) = checkout_state.unwrap_or((None, None));
            checkout_currency(
                clean.map(|clean| !clean),
                local_changes_detected,
                clean.filter(|clean| *clean).and(head_matches),
                service_confirmed,
            )
        });
        // How many such an answer holds is said in one place, from the
        // answer alone: the lane that answered and its marks
        // (`count_sentence`), in every format and in both halves.
        let line_lane =
            exact_line_rows_text.then(|| answer_lane(&result, executed_mode, &input.query));
        let count_format = if count_only_output {
            CountFormat::Count
        } else if requested_paths_output {
            CountFormat::Paths
        } else {
            CountFormat::Rows
        };
        let count_value = result.count.or(result.total).unwrap_or(0).max(0);
        let answer_time = result.query_time_ms;
        // `shown`: the rows the answer lists, or its paths for `paths`.
        let count_words = |rows: usize, paths: usize| {
            line_lane.map(|lane| CountSentence {
                lane,
                format: count_format,
                place: CountPlace::Header,
                shown: if count_format == CountFormat::Paths {
                    paths
                } else {
                    rows
                },
                total: if count_format == CountFormat::Count {
                    count_value
                } else {
                    total
                },
                paths_from_rows: !api_sent_paths,
                query: &input.query,
                mode: executed_mode.as_str(),
                query_time_ms: answer_time,
            })
        };
        let line_row_display = match input.output_format.as_deref() {
            Some(format) if format.eq_ignore_ascii_case("full") => LineRowDisplay::Full,
            Some(_) => LineRowDisplay::Places,
            // Only the caller's own request for content: a route that asks
            // the API for whole lines by default (keyword) keeps the window.
            None if input.include_content == Some(true) => LineRowDisplay::Full,
            None => LineRowDisplay::Bounded,
        };
        let exact_rows_cut = if exact_line_rows_text {
            settle_line_rows(&mut result, executed_mode, &input.query, line_row_display)
        } else {
            0
        };
        // Line rows were asked for and a ranked mode answered: its `minimal`
        // rows carry a chunk's first characters, which the text half does
        // not show, so neither half does.
        if exact_line_rows && !exact_line_rows_text {
            for row in result
                .results
                .iter_mut()
                .filter(|row| !is_memory_result(row))
            {
                row.snippet = None;
            }
        }
        if executed_mode == SearchMode::Keyword {
            keep_verified_keyword_line_texts(&mut result);
        }
        // A places answer's routine literal account: its counts and what lies
        // outside the index, said in one short line.
        let places_literal = result
            .literal_match
            .as_ref()
            .filter(|literal| (places_answer || line_answer) && literal_account_is_routine(literal))
            .and_then(|literal| {
                strict_literal_match(literal, executed_mode)
                    .map(|compact| places_literal_match(compact, literal))
            });
        // A routine absence: in an answer with no rows it is said on the
        // no-results line, in place of a [LITERAL] line.
        let places_absence = places_literal
            .as_ref()
            .filter(|compact| compact.get("found").and_then(Value::as_bool) != Some(true));
        let strict_literal_line = match places_literal.as_ref() {
            Some(_) if no_hits && !scope_invalid && places_absence.is_some() => None,
            Some(compact) => Some(places_literal_line(compact, currency)),
            None => result
                .literal_match
                .as_ref()
                .filter(|_| strict_answer)
                .and_then(|literal| strict_literal_match(literal, executed_mode))
                .and_then(|literal| {
                    literal
                        .get("statement")
                        .and_then(Value::as_str)
                        .map(|statement| {
                            if text_only_answer {
                                format!("[LITERAL] {}", text_alone_statement(statement))
                            } else {
                                format!("[LITERAL] {statement}")
                            }
                        })
                }),
        };

        // High-priority routing/scope/budget banners always render, even in
        // concise mode — suppressing them is how agents end up trusting
        // results from the wrong project, machine, or an unbounded dump.
        if let Some(warning) = project_routing_warning.as_deref() {
            text.push_str(warning);
            text.push('\n');
        }
        if let Some(notice) = scope_widened_notice.as_deref() {
            text.push_str(notice);
            text.push('\n');
        }
        if let Some(note) = index_origin_note.as_deref() {
            text.push_str(note);
            text.push('\n');
        }
        if let Some(warning) = index_trust_warning.as_deref() {
            text.push_str(warning);
            text.push('\n');
        }
        // What the literal check proved (found where, or a checked absence):
        // always shown, so a zero is never read as "search missed it, grep".
        // Text that holds the marks of a pattern and was searched as text
        // says so, with the way to ask for a pattern.
        let searched_as_text = (mode_auto_selected
            && !(server_answer && executed_mode == SearchMode::Pattern))
            .then(|| crate::domains::search_query_kind::searched_as_text_hint(&input.query))
            .flatten();
        if let Some(hint) = searched_as_text {
            // With no concrete mode in the reply, keep the advice without
            // claiming that the server chose text over pattern.
            let hint = if executed_mode == SearchMode::Auto {
                hint.trim_start_matches("Searched as text. ")
            } else {
                hint
            };
            text.push_str(hint);
            text.push('\n');
        }
        if let Some(note) = graph_note.as_deref() {
            text.push_str(note);
            text.push_str(" The rows below are the ordinary search.\n");
        }
        if let Some(banner) = literal_banner.as_deref().filter(|_| !strict_answer) {
            text.push_str(banner);
            text.push('\n');
        }
        // In the compact answer the literal account comes before the rows
        // when it changes how far they can be trusted (an incomplete scan, a
        // fragment, a match ignoring case), so that a cut for size takes
        // rows first; a complete scan that found the text follows the rows.
        let strict_literal_first = strict_answer
            && !no_hits
            && result
                .literal_match
                .as_ref()
                .is_some_and(literal_account_is_a_caveat);
        if strict_literal_first {
            if let Some(line) = strict_literal_line.as_deref() {
                text.push_str(line);
                text.push('\n');
            }
        }
        // No-index / misresolved-scope is no longer surfaced as a distrust
        // banner. The honest signal now lives in the structured
        // `scope_reliability` field (usable / scope_invalid / reason), and scope
        // checkout refresh is triggered automatically — so we don't tell the
        // agent to distrust canonical results or switch away from hosted MCP.
        if let Some(note) = output_budget_note.as_deref() {
            text.push_str(note);
            text.push('\n');
        }
        if project_routing_warning.is_some()
            || scope_widened_notice.is_some()
            || index_origin_note.is_some()
            || index_trust_warning.is_some()
            || (literal_banner.is_some() && (!strict_answer || strict_literal_first))
            || output_budget_note.is_some()
            || graph_note.is_some()
        {
            text.push('\n');
        }

        let mode_fallback_note = if literal_check_complete(&result) {
            mode_fallback_note
                .map(|note| note.replace(BOUNDED_IDENTIFIER_NOTE, "").trim().to_string())
                .filter(|note| !note.is_empty())
        } else {
            mode_fallback_note
        };
        let mode_reason = if server_answer {
            "The server chose the search mode and result order."
        } else {
            mode_reason
        };
        if mode_auto_selected && !concise_text {
            let selected_mode = if server_answer {
                executed_mode
            } else {
                requested_mode
            };
            text.push_str(&format!(
                "Mode auto-selected: `{}`. {}\n",
                selected_mode.as_str(),
                mode_reason
            ));
        }
        // Another mode answered than the one asked for: said in the compact
        // answer too.
        // An answer that is its text says a routine switch from semantic to
        // hybrid by the mode its header names, not by this note.
        let mode_fallback_note = mode_fallback_note
            .map(|note| {
                if text_only_answer {
                    note.replace(SEMANTIC_PREFERS_HYBRID_NOTE, "")
                        .trim()
                        .to_string()
                } else {
                    note
                }
            })
            .filter(|note| !note.is_empty());
        let fallback_note_shown = mode_fallback_note.is_some()
            && (!concise_text || no_hits || (strict_answer && executed_mode != reported_request));
        if let Some(note) = mode_fallback_note
            .as_deref()
            .filter(|_| fallback_note_shown)
        {
            text.push_str(&format!("{}\n", note));
        }
        // The note above holds the caveat about this checkout's own edits;
        // a compact answer that leaves the note out still says the caveat.
        if let Some(caveat) = checkout_note
            .as_deref()
            .filter(|_| strict_answer && !fallback_note_shown)
        {
            text.push_str(caveat);
            text.push('\n');
        }
        if let Some(note) = local_enrichment_warning.as_deref() {
            text.push_str(&format!("{}\n", note));
        }
        if let Some(route) = project_map_route.as_ref() {
            text.push_str(&format_project_map_route_hint(route));
        }
        if !concise_text && (mode_auto_selected || mode_fallback_note.is_some()) {
            text.push('\n');
        }
        // Where the notices end and the answer's rows begin. A source that
        // was not searched is learned after the rows are written, and is
        // said here in the compact answer: before the rows, so that a cut
        // for size takes rows and not the notice.
        let strict_notice_at = text.len();
        // The notices learned after the rows are written.
        let mut late_notices: Vec<String> = Vec::new();
        // Where a compact answer says "No results", if it does.
        let mut strict_miss_headline: Option<(usize, usize)> = None;

        let health_footer = if let Some(health) = index_health.as_ref() {
            if should_surface_index_health_before_results(health, no_hits, scope_invalid) {
                text.push_str(&format_index_health_block(health, concise_text));
                None
            } else if should_append_index_health_footer(health, no_hits, scope_invalid) {
                Some(format_index_health_footer(health, concise_text))
            } else {
                None
            }
        } else {
            None
        };
        // Whether the text cut its own rows or paths for its budget: then the
        // API's refactor cursor, which starts after the API's whole page, is
        // not offered in the text either.
        let mut text_was_cut = false;
        if no_hits && !scope_invalid {
            if let Some(local_probe) = local_path_probe.as_ref() {
                text.push_str(&format!(
                    "Local file path exists: `{}`.\n\n",
                    local_probe.display_path
                ));
            }
        }

        if no_hits {
            if scope_invalid {
                let reason = result.scope_reason.as_deref().unwrap_or("invalid_scope");
                if concise_text {
                    text.push_str(&format!(
                        "Requested search scope is invalid (reason: `{}`).\n",
                        reason
                    ));
                    if let Some(path) = folder_path.as_deref() {
                        text.push_str(&format!("{}\n", scope_refresh_instruction(path)));
                    }
                    text.push('\n');
                } else {
                    text.push_str(&format!(
                        "Requested search scope is invalid (reason: `{}`).\n",
                        reason
                    ));
                    if let Some(remediation) = result.scope_remediation.as_ref() {
                        let requested = remediation
                            .requested_scope
                            .as_deref()
                            .unwrap_or("unknown_scope");
                        let resolved = remediation.resolved_scope.as_deref().unwrap_or("none");
                        text.push_str(&format!(
                            "Requested scope: `{}`. Resolved scope: `{}`.\n",
                            requested, resolved
                        ));
                        if let Some(project_id) = remediation.requested_project_id.as_deref() {
                            text.push_str(&format!("Requested project_id: `{}`.\n", project_id));
                        }
                        if let Some(workspace_id) = remediation.requested_workspace_id.as_deref() {
                            text.push_str(&format!(
                                "Requested workspace_id: `{}`.\n",
                                workspace_id
                            ));
                        }
                    }
                    if let Some(path) = folder_path.as_deref() {
                        text.push_str(&format!(
                            "\nIf scope metadata may be out of date, {}",
                            scope_refresh_instruction(path)
                        ));
                    }
                }
            } else if let Some(note) = exact_line_rows_text
                .then(|| timed_out_note(&result, executed_mode.as_str(), &input.query))
                .flatten()
            {
                // An exhaustive or refactor search that ran out of time before
                // any row: no absence is said.
                text.push_str(&note);
                text.push('\n');
            } else if let Some(absence) = places_absence {
                // A places answer that proved the text absent: one line.
                let headline = places_no_results_text(
                    executed_mode,
                    result.query_time_ms,
                    Some(absence),
                    currency,
                );
                strict_miss_headline = Some((text.len(), text.len() + headline.len()));
                text.push_str(&headline);
            } else if let Some(message) = literal_page
                .then(|| literal_empty_page_message(&result))
                .flatten()
            {
                text.push_str(message);
            } else if let Some((docs, fallback_project_id)) = docs_fallback.as_ref() {
                let scope = fallback_project_id
                    .map(|id| format!(" (project_id: {})", id))
                    .unwrap_or_default();
                text.push_str(&format!(
                    "No codebase results found. This query looks like a docs lookup; found {} docs in ContextStream memory{}:\n\n",
                    docs.len(),
                    scope
                ));

                for (i, doc) in docs.iter().take(10).enumerate() {
                    let title = doc
                        .get("title")
                        .or_else(|| doc.get("name"))
                        .or_else(|| doc.get("summary"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("Untitled");
                    let id = doc.get("id").and_then(|v| v.as_str()).unwrap_or("unknown");
                    let doc_type = doc
                        .get("doc_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("doc");
                    text.push_str(&format!(
                        "{}. **{}** (id: {}) [{}]\n",
                        i + 1,
                        title,
                        id,
                        doc_type
                    ));
                }

                text.push_str(
                    "\nUse memory(action=\"get_doc\", doc_id=\"...\") to open a specific doc or memory(action=\"list_docs\") to browse more.\n",
                );
            } else if !matched_skills.is_empty() {
                text.push_str(&format!(
                    "No codebase results, but found {} matching skill(s):\n\n",
                    matched_skills.len()
                ));
                for (i, skill) in matched_skills.iter().take(5).enumerate() {
                    let name = skill.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                    let title = skill.get("title").and_then(|v| v.as_str()).unwrap_or(name);
                    text.push_str(&format!("{}. **{}** ({})\n", i + 1, title, name));
                }
                text.push_str("\nUse skill(action=\"run\", name=\"...\") to execute or skill(action=\"list\") to browse all skills.\n");
            } else {
                // Positive framing: the search worked, it just confirmed no matches exist
                let mode_str = executed_mode.as_str();
                let timing = result
                    .query_time_ms
                    .map(|ms| format!(" in {}ms", ms))
                    .unwrap_or_default();

                if strict_answer {
                    let headline = if places_answer || line_answer {
                        places_no_results_text(executed_mode, result.query_time_ms, None, None)
                    } else {
                        strict_no_results_text(&input.query, executed_mode, result.query_time_ms)
                    };
                    // Where the miss is said: another source may still
                    // return rows, and then it is said of this project only.
                    strict_miss_headline = Some((text.len(), text.len() + headline.len()));
                    text.push_str(&headline);
                } else if literal_check_found_nothing(&result) {
                    // The [LITERAL] line above says every file was read.
                    text.push_str(&format!(
                        "No match for \"{}\" ({} search{}).\n",
                        input.query, mode_str, timing
                    ));
                    if matches!(executed_mode, SearchMode::Keyword | SearchMode::Pattern) {
                        text.push_str("If you don't know the exact text, mode=\"semantic\" finds conceptual matches.\n");
                    }
                } else {
                    text.push_str(&format!(
                    "Indexed codebase searched{}. Matches did not meet the relevance threshold for \"{}\" ({} search). Narrow or adjust your query:\n\n",
                    timing, input.query, mode_str
                ));

                    // Suggest alternative modes the AI hasn't tried yet
                    match executed_mode {
                        SearchMode::Keyword | SearchMode::Pattern => {
                            text.push_str("  - mode=\"semantic\" — conceptual match, useful when exact text isn't known\n");
                        }
                        SearchMode::Semantic => {
                            text.push_str("  - mode=\"keyword\" — exact text match for specific identifiers or strings\n");
                        }
                        SearchMode::Hybrid => {
                            text.push_str(
                                "  - mode=\"keyword\" — strict text match for exact identifiers\n",
                            );
                            text.push_str("  - mode=\"semantic\" — broader conceptual search\n");
                        }
                        _ => {}
                    }
                    if executed_mode != SearchMode::Exhaustive {
                        text.push_str(
                            "  - mode=\"exhaustive\" — full scan across all indexed files\n",
                        );
                    }
                    text.push_str("  - Rephrase with different terms or fewer words\n");

                    if is_doc_lookup_query(&input.query) {
                        text.push_str(
                        "\nThis looks like a docs query. Try memory(action=\"list_docs\") then memory(action=\"get_doc\", doc_id=\"...\").\n",
                    );
                    }
                }
            }
        } else {
            let timing = result
                .query_time_ms
                .map(|ms| format!(" in {}ms", ms))
                .unwrap_or_default();
            // Where the compact header is, so a page the text cuts for its
            // budget can say how many rows it lists.
            let mut strict_header_at: Option<(usize, usize)> = None;
            let mut text_listed: Option<usize> = None;
            // Where an exact-text answer's rest starts, said on its first
            // line: after the rows the text listed, or the API's next page.
            let mut exact_rest_next: Option<i64> = None;
            let unchecked = regex_unchecked_rows(&result.results);
            // A row the server checked and found without the text is marked
            // when another row of the page holds it: there the mark tells the
            // rows apart. (A page of rows matched by meaning, none of which
            // holds the words as written, is not marked row by row.)
            let mark_lacking_rows = result.results.iter().any(row_lacks_text)
                && result
                    .results
                    .iter()
                    .any(|item| row_check(item.metadata.as_ref()) == RowCheck::Holds);
            // A row the server did not check is marked in every mode; that
            // the server cannot run a regex is said of a pattern only.
            let unchecked_label = if executed_mode == SearchMode::Pattern {
                REGEX_UNCHECKED_ROW_LABEL
            } else {
                UNCHECKED_ROW_LABEL
            };
            if unchecked > 0 && executed_mode == SearchMode::Pattern {
                text.push_str(&regex_unchecked_header(
                    result.results.len() - unchecked,
                    unchecked,
                    &input.query,
                    executed_mode.as_str(),
                    &timing,
                ));
            } else if strict_answer {
                let header =
                    if let Some(words) = count_words(result.results.len(), result.paths.len()) {
                        count_sentence(&words)
                    } else {
                        strict_results_header(
                            total,
                            result.results.len().max(result.paths.len()),
                            count_only_output,
                            count_only_output && result.count_is_lower_bound == Some(true),
                            header_query,
                            executed_mode.as_str(),
                            result.query_time_ms,
                        )
                    };
                strict_header_at = Some((text.len(), text.len() + header.len()));
                text.push_str(&header);
            } else if let Some(words) = count_words(result.results.len(), result.paths.len()) {
                // The complete answer says the same count.
                text.push_str(&count_sentence_complete_answer(&words));
            } else {
                text.push_str(&format!(
                    "\u{1f50d} {} results for \"{}\" ({} search{}):\n\n",
                    total,
                    input.query,
                    executed_mode.as_str(),
                    timing
                ));
            }
            if unchecked > 0 && executed_mode != SearchMode::Pattern {
                text.push_str(&format!(
                    "{unchecked} of the rows below {} not checked against the query by the server (marked).\n",
                    if unchecked == 1 { "was" } else { "were" }
                ));
            }

            // Honest provenance when the server's zero-result recovery found
            // these rows via fast-tier query rewrites instead of the original
            // query — agents can reuse the echoed rewrites directly.
            if result.recovered_via_rewrite == Some(true) {
                let rewrites = result
                    .rewritten_queries
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|query| format!("\"{}\"", query))
                    .collect::<Vec<_>>()
                    .join(", ");
                if rewrites.is_empty() {
                    text.push_str(
                        "0 direct hits for the original query — results recovered via server-side query rewrite.\n\n",
                    );
                } else {
                    text.push_str(&format!(
                        "0 direct hits for the original query — results recovered via server-side rewrites: {}.\n\n",
                        rewrites
                    ));
                }
            }

            // Result rows are numbered by their place in the whole result, so a
            // later page continues the numbering (#460). Paths are not: the
            // offset counts rows, and one file can hold several.
            let page_offset = resolved_offset.unwrap_or(0).max(0);
            let past_end_note = match count_words(0, 0) {
                // A line-row answer says it from its lane, as its header does.
                Some(words) if total > 0 && page_offset >= total => {
                    Some(count_sentence(&CountSentence {
                        place: CountPlace::PastEnd {
                            offset: page_offset,
                            limit: resolved_limit,
                        },
                        total,
                        ..words
                    }))
                }
                Some(_) => None,
                None => search_page_past_end_note(page_offset, total, resolved_limit),
            };
            // Line rows (their place in the API's page) the text shows as
            // their place because the line alone does not fit.
            let mut unfit_rows: Vec<u64> = Vec::new();
            if requested_paths_output {
                for (idx, path) in result.paths.iter().enumerate() {
                    // The row a path was made from says whose project it
                    // is from and whether the server checked it.
                    let row = result
                        .results
                        .get(idx)
                        .filter(|row| row.file_path.as_deref() == Some(path.as_str()));
                    let mut line = format!("{}. {}", idx + 1, path);
                    if let Some(row) = row {
                        if let (Some(row_project), Some(searched)) =
                            (result_row_project_id(row), resolved_project_id)
                        {
                            if !row_project.eq_ignore_ascii_case(&searched.to_string()) {
                                line.push_str(&format!(
                                    " [project {}]",
                                    truncate_json_string(row_project, 64)
                                ));
                            }
                        }
                        if row_is_regex_unchecked(row) {
                            line.push(' ');
                            line.push_str(unchecked_label);
                        }
                    }
                    line.push('\n');
                    let Some(line) =
                        fit_text_row(text.len(), line, search_text_row_budget(), idx == 0)
                    else {
                        // A client with the text alone is told where the
                        // paths left out are: after these on a page that
                        // counts files, else on a smaller page.
                        let left = result.paths.len() - idx;
                        if matches!(line_lane, Some(AnswerLane::Page { .. })) {
                            // The pattern lane pages by rows: no offset
                            // counted in files reaches these.
                            text.push_str(&format!(
                                "… +{left} more file(s) of this page omitted to stay within the output budget; the search pages by rows, not files, so no offset lists them: ask again with a smaller limit (rows).\n"
                            ));
                        } else if executed_mode == SearchMode::Exhaustive {
                            text.push_str(&format!(
                                "… +{left} more path(s) omitted to stay within the output budget. Pass offset={} for them.\n",
                                page_offset as usize + idx
                            ));
                        } else {
                            text.push_str(&format!(
                                "… +{left} more path(s) omitted to stay within the output budget; ask again with limit={idx} to page through them.\n"
                            ));
                        }
                        text_listed = Some(idx);
                        break;
                    };
                    text.push_str(&line);
                }
                if result.paths.is_empty() {
                    if let Some(note) = &past_end_note {
                        text.push_str(note);
                    }
                } else if text_listed.is_some() {
                    // The note above says where the next paths are.
                } else if strict_answer && result.has_more != Some(false) {
                    if let Some(next) = result.next_offset.filter(|next| *next > page_offset) {
                        text.push_str(&format!("More: offset={next}\n"));
                    }
                }
            } else if result.results.is_empty() {
                match &past_end_note {
                    Some(note) => text.push_str(note),
                    // The header of a compact answer already gives the count.
                    None if strict_answer => {}
                    None => text.push_str(
                        "Server returned compact output (count/paths). Rerun with output_format=\"full\" for detailed result rows.\n\n",
                    ),
                }
            } else {
                // The rows in the API's order. With memory asked for, a memory
                // row is listed where the API ranked it, numbered among the
                // code rows and labelled as memory: the API places the best
                // memory row it holds no lower than third, and a section after
                // every code row numbered it last on a full page.
                let listed_results: Vec<&mcp_types::api::SearchResult> = result
                    .results
                    .iter()
                    .filter(|item| include_memory || !is_memory_result(item))
                    .collect();
                let code_results: Vec<&mcp_types::api::SearchResult> = listed_results
                    .iter()
                    .copied()
                    .filter(|item| !is_memory_result(item))
                    .collect();

                // Show content snippets by default so agents can act on results
                // directly without falling back to Grep/Read. Only suppress for
                // explicitly compact output or very large result sets.
                let explicitly_suppressed = input
                    .output_format
                    .as_deref()
                    .map(|f| {
                        f.eq_ignore_ascii_case("paths")
                            || f.eq_ignore_ascii_case("count")
                            || f.eq_ignore_ascii_case("minimal")
                    })
                    .unwrap_or(false);
                let show_content = !explicitly_suppressed
                    && (input.include_content.unwrap_or(true)
                        || input
                            .output_format
                            .as_deref()
                            .map(|f| f.eq_ignore_ascii_case("full"))
                            .unwrap_or(false));

                // Format code results within the hard character budget. The
                // row cap above bounds count; this bounds rendered bytes so
                // pathological rows (large snippets) still cannot blow the
                // harness tool-result limit.
                // An answer that goes out as its text alone has the whole
                // budget: no structured half goes beside it.
                let output_budget = if text_only_answer {
                    search_text_alone_row_budget()
                } else {
                    search_text_row_budget()
                };
                let mut lines: Vec<(String, Option<u64>)> = Vec::new();
                // Each line row's place alone, for when its line does not fit.
                let mut place_lines: Vec<Option<String>> = Vec::new();
                // Only the API's own scores are shown: a row the tool found
                // itself in the checkout has none.
                let api_scored: Vec<&mcp_types::api::SearchResult> = code_results
                    .iter()
                    .copied()
                    .filter(|item| row_local_source(item.metadata.as_ref()).is_none())
                    .collect();
                let show_scores = scores_follow_order(&api_scored);
                for (display, item) in listed_results.iter().enumerate() {
                    let position = page_offset as usize + display + 1;
                    if is_memory_result(item) {
                        // A memory row's score is on its own scale: it is
                        // listed by its place, without one, and none of the
                        // code rows' labels apply to it.
                        let mut unscored = (*item).clone();
                        unscored.score = None;
                        lines.push((
                            format_result_line(position, &unscored, show_content),
                            api_row_of_result(item),
                        ));
                        place_lines.push(None);
                        continue;
                    }
                    let scored =
                        if show_scores && row_local_source(item.metadata.as_ref()).is_none() {
                            std::borrow::Cow::Borrowed(*item)
                        } else {
                            let mut unscored = (*item).clone();
                            unscored.score = None;
                            std::borrow::Cow::Owned(unscored)
                        };
                    // An exact-text row reads like grep's: its line on the
                    // row. So does a keyword or pattern row the API built as
                    // one matching line, when the answer shows text.
                    let exact_line = if exact_line_rows_text {
                        format_exact_line_row(position, &scored, true)
                    } else if show_content
                        && executed_mode == SearchMode::Keyword
                        && is_literal_line_row(item)
                        && keyword_literal(&result, item).is_some()
                    {
                        // A keyword row the API built as one matching line:
                        // its line beside its place when the tool verifies
                        // the literal text on the line it shows, else its
                        // place only.
                        Some(
                            format_verified_keyword_line_row(position, &scored, &result)
                                .unwrap_or_else(|| format_result_line(position, &scored, false)),
                        )
                    } else {
                        None
                    };
                    let line = exact_line
                        .unwrap_or_else(|| format_result_line(position, &scored, show_content));
                    // Whose project the row is from, when it is not the
                    // searched one: the text says it as the structured
                    // answer does.
                    let project_label = widened_row_label(item).or_else(|| {
                        let row_project = result_row_project_id(item)?;
                        let searched = resolved_project_id?.to_string();
                        (strict_answer && !row_project.eq_ignore_ascii_case(&searched))
                            .then(|| format!("[project {}]", truncate_json_string(row_project, 64)))
                    });
                    let label = |line: String| {
                        let line = label_widened_scope_row(line, project_label.as_deref());
                        let line = label_widened_scope_row(
                            line,
                            row_is_regex_unchecked(item).then_some(unchecked_label),
                        );
                        label_widened_scope_row(
                            line,
                            (mark_lacking_rows && row_lacks_text(item))
                                .then_some(LACKS_TEXT_ROW_LABEL),
                        )
                    };
                    let place_line = exact_line_rows_text
                        .then(|| {
                            let mut place = (*scored).clone();
                            place.snippet = None;
                            place.content = None;
                            format_exact_line_row(position, &place, true)
                        })
                        .flatten()
                        .map(&label);
                    lines.push((label(line), api_row_of_result(item)));
                    place_lines.push(place_line);
                }
                // A page the text cuts for its budget lists the API's first
                // rows of the page, as the structured cut does: the rows with
                // the lowest places that fit, in the answer's order. The next
                // page starts at the first place left out, so no row comes
                // twice and every page moves on (the first place is always
                // listed, cut to the room left when it alone does not fit).
                let room = output_budget.saturating_sub(text.len());
                let mut next_row_offset = None;
                let printed: Vec<(String, Option<u64>)> = if lines
                    .iter()
                    .map(|(line, _)| line.len())
                    .sum::<usize>()
                    <= room
                {
                    std::mem::take(&mut lines)
                } else {
                    let mut by_place: Vec<usize> = (0..lines.len()).collect();
                    by_place.sort_by_key(|index| lines[*index].1.unwrap_or(u64::MAX));
                    let mut chosen = vec![false; lines.len()];
                    let mut used = 0usize;
                    for (rank, index) in by_place.iter().copied().enumerate() {
                        let line = std::mem::take(&mut lines[index].0);
                        let whole = line.clone();
                        let fitted =
                            fit_text_row(text.len() + used, line, output_budget, rank == 0).map(
                                |fitted| match place_lines[index].take() {
                                    // A line row's text is never shortened
                                    // or marked as cut for size: the row
                                    // shows its place, in both halves.
                                    Some(place) if fitted != whole => {
                                        unfit_rows.extend(lines[index].1);
                                        fit_text_row(text.len() + used, place, output_budget, true)
                                            .unwrap_or(fitted)
                                    }
                                    _ => fitted,
                                },
                            );
                        match fitted {
                            Some(fitted) => {
                                used += fitted.len();
                                lines[index].0 = fitted;
                                chosen[index] = true;
                            }
                            None => break,
                        }
                    }
                    let first_left_out = lines
                        .iter()
                        .zip(&chosen)
                        .filter(|(_, chosen)| !**chosen)
                        .filter_map(|((_, place), _)| *place)
                        .min();
                    next_row_offset =
                        first_left_out.map(|first| page_offset as usize + first as usize);
                    lines
                        .into_iter()
                        .zip(chosen)
                        .filter(|(_, chosen)| *chosen)
                        .map(|(line, _)| line)
                        .collect()
                };
                let omitted_rows = listed_results.len() - printed.len();
                let idx = printed.len();
                if omitted_rows > 0 {
                    text_listed = Some(printed.len());
                }
                for (line, _) in &printed {
                    text.push_str(line);
                }
                if omitted_rows > 0 {
                    let next_offset = next_row_offset.unwrap_or(page_offset as usize + idx);
                    if exact_line_rows_text {
                        exact_rest_next = Some(next_offset as i64);
                    }
                    text.push_str(&format!(
                        "… +{} more result(s) omitted to stay within the output budget. Paginate with offset={}, or use output_format=\"paths\"/\"minimal\".\n",
                        listed_results.len() - printed.len(),
                        next_offset
                    ));
                } else {
                    // The header counts every match: say when fewer are listed
                    // (#313). Only the server knows where its next page starts,
                    // so the offset comes from its next_offset (#324).
                    let offset = page_offset;
                    let shown = idx as i64;
                    if shown < total - offset {
                        // A page the server marks as the last has no next one.
                        let next = result
                            .next_offset
                            .filter(|next| *next > offset && result.has_more != Some(false));
                        match next {
                            // An exact-text answer says on its first line
                            // where the rest starts (a refactor page with a
                            // cursor is continued by the cursor instead).
                            Some(next)
                                if strict_answer
                                    && exact_line_rows_text
                                    && result.next_cursor.is_none() =>
                            {
                                exact_rest_next = Some(next);
                            }
                            // The header of a compact answer says how many
                            // of how many are listed.
                            Some(next) if strict_answer => {
                                text.push_str(&format!("More: offset={next}\n"));
                            }
                            _ => {
                                // A line-row answer's footer is said from its
                                // lane, as its header is.
                                let footer = match count_words(shown as usize, 0) {
                                    Some(words) => count_sentence(&CountSentence {
                                        place: CountPlace::Footer { offset },
                                        format: CountFormat::Rows,
                                        total,
                                        ..words
                                    }),
                                    None => search_page_shown_line(offset, shown, total),
                                };
                                text.push_str(&footer);
                                if let Some(next) = next {
                                    text.push_str(&format!(
                                        " Pass offset={next} for the next page."
                                    ));
                                }
                                text.push('\n');
                            }
                        }
                    }
                }
            }

            // The rows the text shows as their place for size are places in
            // the structured half too.
            for row in result.results.iter_mut() {
                if api_row_of_result(row).is_some_and(|place| unfit_rows.contains(&place)) {
                    row.snippet = None;
                    row.content = None;
                }
            }

            // A page the text cut for its budget says in its header how many
            // rows or paths it lists; an exact-text answer that does not hold
            // every row also says there the one call that returns the rest.
            let rest_clause = [
                line_lane.and_then(|lane| {
                    exact_rest_next.and_then(|next| exact_rows_rest_clause(lane, total, next))
                }),
                exact_rows_cut_clause(exact_rows_cut, unfit_rows.len()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            let rest_clause = (!rest_clause.is_empty()).then(|| rest_clause.join(" "));
            if let Some((start, end)) = strict_header_at {
                if text_listed.is_some() || rest_clause.is_some() {
                    let listed =
                        text_listed.unwrap_or(result.results.len().max(result.paths.len()));
                    let paths_listed = text_listed.unwrap_or(result.paths.len());
                    let rows_listed = text_listed.unwrap_or(result.results.len());
                    let mut header = if let Some(words) = count_words(rows_listed, paths_listed) {
                        count_sentence(&words)
                    } else {
                        strict_results_header(
                            total,
                            listed,
                            count_only_output,
                            count_only_output && result.count_is_lower_bound == Some(true),
                            header_query,
                            executed_mode.as_str(),
                            result.query_time_ms,
                        )
                    };
                    if let Some(clause) = rest_clause.as_deref() {
                        header = format!("{}. {clause}\n", header.trim_end());
                    }
                    text.replace_range(start..end, &header);
                }
            }

            text_was_cut = text_listed.is_some();

            // Verbose mode includes full JSON payload in text for debugging.
            // Concise mode keeps this in structured content only. The dump is
            // skipped when it would exceed the output budget — the same data
            // is always available in structured content.
            if !concise_text && !requested_paths_output {
                if let Some(json) = verbose_results_dump(&result, exact_line_rows_text) {
                    if text.len() + json.len() <= search_text_output_budget() {
                        text.push_str("\n--- Full Results ---\n");
                        text.push_str(&json);
                    } else {
                        text.push_str(
                            "\n--- Full Results omitted (output budget); see structured content ---\n",
                        );
                    }
                }
            }
        }

        // Append graph enrichment if available
        if let Some(ref ctx) = graph_context {
            text.push_str("\n[GRAPH_CONTEXT] Code relationships for these results:\n");
            for entry in &ctx.entries {
                if entry.component_name.ends_with("(deps)") {
                    text.push_str(&format!(
                        "- `{}` depends on: {}\n",
                        entry.component_name,
                        entry.used_by.join(", ")
                    ));
                } else {
                    text.push_str(&format!(
                        "- `{}` is used in: {}\n",
                        entry.component_name,
                        entry.used_by.join(", ")
                    ));
                }
            }
            text.push_str(
                "Use graph(action=\"dependencies|impact|usages|call_path\") for deeper analysis.\n",
            );
        }
        // The graph's alerts are advice for reading the code: an answer that
        // lists no row's text (`minimal`, `paths`, `count`) leaves them to the
        // complete one.
        let signals_shown = !(strict_answer && format_lists_no_text(strict_format.as_deref()));
        if let Some(signals_block) =
            format_search_graph_signals(&result.graph_signals).filter(|_| signals_shown)
        {
            text.push_str(&signals_block);
        }
        if let Some(footer) = health_footer.as_deref() {
            text.push_str(footer);
        }
        if let Some(note) = refactor_cursor_continuation_note(&result).filter(|_| !text_was_cut) {
            text.push('\n');
            text.push_str(note);
            text.push('\n');
        }

        // Two-tier scope diagnostics:
        //   * Actionable issues (invalid scope, stale index, remediation
        //     notes) always surface — the user needs to know.
        //   * Routine signals (`fallback_used=true` with a ready index)
        //     only surface when CONTEXTSTREAM_DEBUG is on; otherwise they
        //     read as errors even though the search succeeded.
        // Structured diagnostics remain in the JSON payload for programmatic
        // consumers regardless of which text tier is used.
        if is_debug_enabled() {
            if let Some(diag_text) = scope_diag.to_diagnostic_text() {
                text.push_str(&format!("\n[SCOPE_DIAGNOSTICS] {}\n", diag_text));
            }
        } else if let Some(actionable) = scope_diag.to_actionable_text() {
            if strict_answer {
                // Before the rows, with the other notices.
                late_notices.push(format!("[SCOPE] {actionable}"));
            } else {
                text.push_str(&format!("\n[SCOPE] {}\n", actionable));
            }
        }

        let fallback_depth = fallback_stages.len().saturating_sub(1);
        let mut structured = search_response_structured_value(&result);
        // A line-row answer shows a linked workspace's rows as places, also
        // when no report of the workspace lets the answer list them (the raw
        // rows would stay in it, with their text).
        if exact_line_rows_text {
            linked_rows_as_places(&mut structured);
        }
        // A pattern search's `paths` page says in the structured half too
        // that it is one page of rows not all checked.
        // The structured half says what the count says: a page lane's note
        // when the answer has rows, and that a total is a lower bound.
        if let (Some(lane), Some(object)) = (line_lane, structured.as_object_mut()) {
            let has_rows = match count_format {
                CountFormat::Count => count_value > 0,
                _ => !result.results.is_empty() || !result.paths.is_empty(),
            };
            if let Some((key, note)) = count_note(lane, count_format, has_rows) {
                object.insert(key.to_string(), Value::from(note));
            }
            if count_is_lower_bound(lane) {
                object.insert("count_is_lower_bound".to_string(), Value::Bool(true));
            }
            if let Some(note) = timed_out_note(&result, executed_mode.as_str(), &input.query) {
                object.insert("timeout_note".to_string(), Value::from(note));
            }
        }
        if let (Some(hint), Some(object)) = (searched_as_text, structured.as_object_mut()) {
            object.insert("query_note".to_string(), Value::from(hint));
        }
        // Index freshness diagnostics (`index_trust`, `index_health`) are for
        // CONTEXTSTREAM_DEBUG and `project(action="index_status")`, not the
        // default answer: agents relayed an age as "the index is stale" and
        // switched to grep while the server was keeping the index current.
        let freshness_diagnostics = is_debug_enabled();
        if let Some(obj) = structured.as_object_mut() {
            if !freshness_diagnostics {
                obj.remove("index_trust");
                obj.remove("ingested_at_max");
            }
            if let Some(diagnostics) = index_trust_diagnostics
                .as_ref()
                .filter(|_| freshness_diagnostics)
            {
                obj.insert(
                    "index_trust".to_string(),
                    serde_json::to_value(diagnostics).unwrap_or_default(),
                );
            }
            // A positive, compact source line when the server confirms the
            // index holds the remote branch head.
            if let Some(canonical) = result
                .index_trust
                .as_ref()
                .and_then(|trust| trust.canonical.as_ref())
                .filter(|canonical| canonical.is_current())
            {
                obj.insert(
                    "index_source".to_string(),
                    serde_json::json!({
                        "repository": canonical.repository,
                        "branch": canonical.branch,
                        "head": canonical
                            .head_sha
                            .as_deref()
                            .map(|sha| sha.chars().take(12).collect::<String>()),
                        "current": true,
                    }),
                );
            }
            if let Some(warning) = project_routing_warning.as_deref() {
                obj.insert(
                    "project_routing_warning".to_string(),
                    serde_json::json!(warning),
                );
            }
            if let Some(note) = index_origin_note.as_deref() {
                obj.insert("index_origin_warning".to_string(), serde_json::json!(note));
            }
            if let Some(note) = output_budget_note.as_deref() {
                obj.insert("output_budget".to_string(), serde_json::json!(note));
            }
            if let Some(requested_id) = requested_explicit_project_id {
                obj.insert(
                    "requested_explicit_project_id".to_string(),
                    serde_json::json!(requested_id.to_string()),
                );
                obj.insert(
                    "effective_explicit_project_id".to_string(),
                    serde_json::json!(explicit_project_id.map(|id| id.to_string())),
                );
                obj.insert(
                    "explicit_project_autocorrected".to_string(),
                    serde_json::json!(Some(requested_id) != explicit_project_id),
                );
            }
            if resolved_project_id != project_id {
                obj.insert(
                    "original_project_id".to_string(),
                    serde_json::json!(project_id.map(|id| id.to_string())),
                );
            }
            obj.insert(
                "resolved_project_id".to_string(),
                serde_json::json!(resolved_project_id.map(|id| id.to_string())),
            );
            obj.insert(
                "resolution_rank".to_string(),
                serde_json::json!(resolved_candidate_index),
            );
            if let Some(health) = index_health.as_ref().filter(|_| freshness_diagnostics) {
                obj.insert(
                    "index_health".to_string(),
                    serde_json::json!({
                        "freshness": health.freshness,
                        "confidence": health.confidence,
                        "age_hours": health.age_hours,
                        "scope_match": health.scope_match,
                        "drift_detected": health.drift_detected,
                        "changed_file_count": health.changed_file_count,
                        "indexed_at": health.indexed_at,
                        "recommendation": health.recommendation,
                    }),
                );
            }
            // Calm, machine-readable scope/usability signal. This is where the
            // honest signals live now that the pre-results distrust banners are
            // suppressed (B1/B2): a structured consumer sees scope mismatch /
            // invalidity / active repair without the prose that steered agents
            // toward `git grep`.
            {
                let (scope_match, drift_detected) = index_health
                    .as_ref()
                    .map(|health| (health.scope_match, health.drift_detected))
                    .unwrap_or((true, false));
                let (scope_match, reason) = scope_reliability_reason(ScopeReliabilityInputs {
                    scope_invalid,
                    health_scope_match: scope_match,
                    health_freshness: index_health.as_ref().map(|health| health.freshness),
                    drift_detected,
                    scope_widened: scope_widened_notice.is_some(),
                    resolved_project_id,
                    canonical_index_ready: search_result_reports_canonical_ready(&result),
                });
                if let Some(notice) = scope_widened_notice.as_deref() {
                    obj.insert("scope_widened".to_string(), serde_json::json!(notice));
                }
                obj.insert(
                    "scope_reliability".to_string(),
                    serde_json::json!({
                        // Results are usable unless the backend flagged that no
                        // matching index exists at all.
                        "usable": !scope_invalid,
                        "scope_match": scope_match,
                        "scope_invalid": scope_invalid,
                        "reason": reason,
                        "repair": {
                            "attempted": active_index_repair.attempted,
                            "succeeded": active_index_repair.succeeded,
                            "complete": active_index_repair.complete,
                            "reason": active_index_repair.reason,
                        },
                    }),
                );
            }
            obj.insert(
                "active_index_repair".to_string(),
                serde_json::json!({
                    "attempted": active_index_repair.attempted,
                    "succeeded": active_index_repair.succeeded,
                    "complete": active_index_repair.complete,
                    "reason": active_index_repair.reason,
                    "age_secs_before": active_index_repair.age_secs_before,
                    "changed_file_count": active_index_repair.changed_file_count,
                    "files_indexed": active_index_repair.files_indexed,
                    "elapsed_ms": active_index_repair.elapsed_ms,
                    "timed_out": active_index_repair.timed_out,
                    "error": active_index_repair.error,
                    "post_search_background_reingest": stale_reingest_note,
                }),
            );
            if result.recovered_via_rewrite == Some(true) {
                obj.insert(
                    "rewrite_recovery".to_string(),
                    serde_json::json!({
                        "recovered_via_rewrite": true,
                        "rewritten_queries": result.rewritten_queries.clone(),
                    }),
                );
            }
            if let Some(local_probe) = local_path_probe.as_ref() {
                obj.insert(
                    "local_path_probe".to_string(),
                    serde_json::json!({
                        "display_path": local_probe.display_path,
                        "parent_dir": local_probe.parent_dir,
                    }),
                );
            }
            if !dirty_file_hints.is_empty() {
                obj.insert(
                    "session_dirty_files".to_string(),
                    serde_json::json!({
                        // Every changed file, not the sample listed below.
                        "count": repair_file_hints.len().max(dirty_file_hints.len()),
                        "files": dirty_file_hints
                            .iter()
                            .map(|item| serde_json::json!({
                                "absolute_path": item.absolute_path,
                                "display_path": item.display_path,
                                "modified_at": item.modified_at.map(|ts| ts.to_rfc3339()),
                                "exists": item.exists,
                            }))
                            .collect::<Vec<_>>(),
                    }),
                );
            }
            if let Some(hint) = hot_paths_hint.as_ref() {
                obj.insert(
                    "hot_path_hint".to_string(),
                    serde_json::json!({
                        "active": true,
                        "path_count": hint.entries.len(),
                        "confidence": hint.confidence,
                        "guardrail": "activity_advisory_exact_relevance_authoritative",
                        "fallback_behavior": "if no affinity match, baseline ranking remains unchanged",
                    }),
                );
            } else {
                obj.insert(
                    "hot_path_hint".to_string(),
                    serde_json::json!({
                        "active": false,
                        "fallback_behavior": "baseline ranking only",
                    }),
                );
            }
            if let Some(route) = project_map_route.as_ref() {
                obj.insert("project_map_route".to_string(), serde_json::json!(route));
            }
            if let Some((docs, fallback_project_id)) = docs_fallback {
                let docs_count = docs.len();
                obj.insert(
                    "memory_docs_fallback".to_string(),
                    serde_json::json!({
                        "project_id": fallback_project_id.map(|id| id.to_string()),
                        "docs": docs,
                        "count": docs_count,
                    }),
                );
            }
            obj.insert(
                "memory_inclusion".to_string(),
                serde_json::json!({
                    "enabled": include_memory,
                    "requested_override": input.include_memory,
                    "memory_query_intent": memory_query_intent,
                    "code_query_intent": code_query_intent,
                    "project_scoped": prefers_project_scope,
                    "reason": memory_decision.reason,
                }),
            );
            obj.insert(
                "skills_enrichment".to_string(),
                serde_json::json!({
                    "enabled": skill_query_intent,
                    "query_intent": skill_query_intent,
                    "adaptive_threshold": adaptive_skill_threshold,
                    "matched_count_before_threshold": matched_skills_before_threshold,
                    "matched_count": matched_skills.len(),
                    "reason": skills_enrichment_reason,
                }),
            );
            obj.insert(
                "search_explainability".to_string(),
                serde_json::json!({
                    "requested_mode": reported_request.as_str(),
                    "executed_mode": executed_mode.as_str(),
                    "mode_reason": mode_reason,
                    "fallback_note": mode_fallback_note,
                    "fallback_stages": fallback_stages.clone(),
                    "fallback_depth": fallback_depth,
                    "broad_fallbacks_enabled": allow_broad_fallbacks,
                    "top_result_confidence_band": result_confidence_band(result.results.first()),
                    "top_result_score": result.results.first().and_then(|item| item.score),
                    "memory_reason_code": memory_decision.reason,
                    "skill_threshold": adaptive_skill_threshold,
                    "hybrid_retry_threshold": adaptive_hybrid_retry_threshold(&input.query),
                    "semantic_switch_min_improvement": adaptive_semantic_switch_improvement(&input.query),
                    "token_demotions": token_demotions,
                    "local_enrichment": {
                        "result_count": local_enrichment_count_total,
                        "diagnostic": local_enrichment_diagnostic,
                        "warning": local_enrichment_warning,
                    },
                }),
            );
            if let Some(top) = result.results.first() {
                obj.insert(
                    "why_this_result".to_string(),
                    serde_json::json!({
                        "file_path": top.file_path,
                        "start_line": top.start_line,
                        "score": top.score,
                        "confidence_band": result_confidence_band(Some(top)),
                        "origin": top.origin,
                    }),
                );
            }
            if !matched_skills.is_empty() {
                obj.insert(
                    "matched_skills".to_string(),
                    serde_json::json!(matched_skills),
                );
                if !no_hits {
                    text.push_str(&format!(
                        "\n\nAlso found {} related skill(s): ",
                        matched_skills.len()
                    ));
                    let names: Vec<&str> = matched_skills
                        .iter()
                        .filter_map(|s| s.get("name").and_then(|v| v.as_str()))
                        .collect();
                    text.push_str(&names.join(", "));
                    text.push_str(". Use skill(action=\"run\", name=\"...\") to execute.");
                }
            }

            // Inject scope diagnostics into structured output (requirement #6)
            if scope_diag.has_issues() {
                obj.insert(
                    "scope_diagnostics".to_string(),
                    serde_json::json!({
                        "scope_valid": scope_diag.scope_valid,
                        "scope_reason": scope_diag.scope_reason,
                        "fallback_used": scope_diag.fallback_used,
                        "fallback_reason": scope_diag.fallback_reason,
                        "project_index_state": scope_diag.project_index_state,
                        "remediation_attempted": scope_diag.remediation_attempted,
                        "remediation_note": scope_diag.remediation_note,
                    }),
                );
            }
        }

        // Cross-search VCS when query has repo/PR/issue signals and workspace is known
        if resolved_include_vcs {
            if let Some(ws_id) = workspace_id {
                let _vcs_stage = StageTimer::new("vcs_ms");
                let vcs_base = format!("/integrations/workspaces/{}/vcs", ws_id);
                let vcs_search_url = format!(
                    "{}/search?q={}&per_page=10",
                    vcs_base,
                    urlencoding::encode(&input.query)
                );
                if let Ok(Ok(vcs_data)) = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    self.client.get::<serde_json::Value>(&vcs_search_url),
                )
                .await
                {
                    {
                        let vcs_items = extract_vcs_search_items(&vcs_data);
                        if !vcs_items.is_empty() {
                            text.push_str(&format!(
                                "\n[VCS_SEARCH] Also found {} result(s) in linked repositories.\n",
                                vcs_items.len()
                            ));
                            for item in vcs_items.iter().take(5) {
                                let title = item
                                    .get("title")
                                    .or_else(|| item.get("path"))
                                    .or_else(|| item.get("name"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("match");
                                let item_type = item
                                    .get("type")
                                    .or_else(|| item.get("object_type"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("result");
                                text.push_str(&format!("  [{}] {}\n", item_type, title));
                            }
                            text.push_str(
                                "Use vcs(action=\"search_vcs\"|\"search_code\") for full results.\n",
                            );
                            if let Some(obj) = structured.as_object_mut() {
                                obj.insert(
                                    "vcs_search_results".to_string(),
                                    serde_json::json!({
                                        "count": vcs_items.len(),
                                        "items": vcs_items,
                                    }),
                                );
                            }
                        }
                    }
                }
            }
        }

        // Cross-project working set: the primary project's related projects
        // get a labelled section of their own after the primary result, so a
        // session in one project also finds the code it calls in another.
        // Their searches started beside the primary one; a search that
        // resolved to another project than expected starts them now. Either
        // way the answer waits at most RELATED_GRACE_AFTER_PRIMARY for them.
        // The routine literal account follows the rows.
        if let Some(line) = strict_literal_line
            .as_deref()
            .filter(|_| !strict_literal_first)
        {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(line);
            text.push('\n');
        }
        let row_verifier = strict_answer.then(|| RowVerifier::new(&input.query, executed_mode));
        let mut related_without_match = 0usize;
        let mut searched_notes: Vec<String> = Vec::new();
        // The other sources that returned rows, and how many each.
        let mut other_sources: Vec<(String, String)> = Vec::new();
        if let Some(primary_id) = resolved_project_id.filter(|_| related_pass_allowed) {
            let _related_stage = StageTimer::new("related_wait_ms");
            let pass = match related_pass.take() {
                Some(pass) if pass.primary == primary_id => pass,
                _ => RelatedSearchPass::start(
                    &self.client,
                    requested_mode,
                    &base_params,
                    &input.query,
                    callers_keyword_name.as_deref(),
                    primary_id,
                ),
            };
            let outcome = pass.finish_within(RELATED_GRACE_AFTER_PRIMARY).await;
            record_stage(
                "related_with_hits",
                Value::from(outcome.sections.len() as u64),
            );
            let notes = append_related_project_results_in_format(
                &mut text,
                &mut structured,
                &outcome.sections,
                row_verifier.as_ref(),
                // Rows of other sources are not verified line by line: in an
                // exact-text answer they are places only.
                if exact_line_rows_text {
                    Some("minimal")
                } else {
                    input.output_format.as_deref().filter(|_| strict_answer)
                },
            );
            if strict_answer {
                // The projects that answered with no row and no count.
                related_without_match = outcome.searched.saturating_sub(outcome.sections.len());
                searched_notes.extend(notes);
            }
            match outcome.skipped.as_ref().filter(|_| strict_answer) {
                // Related projects that were not searched: the absence of
                // their rows is not an answer.
                Some(skipped) => {
                    let mut line = String::new();
                    append_related_skip(&mut line, &mut structured, Some(skipped));
                    late_notices.push(line.trim().to_string());
                }
                None => append_related_skip(&mut text, &mut structured, outcome.skipped.as_ref()),
            }
        }
        drop(related_pass);

        // Shared knowledge: the code the API found in the workspaces linked to this one,
        // after this workspace's own results.
        searched_notes.extend(
            crate::domains::linked_workspaces::append_linked_code_in_format(
                &mut text,
                &mut structured,
                &result.linked_results,
                &result.linked_workspaces,
                row_verifier.as_ref(),
                if exact_line_rows_text {
                    Some("minimal")
                } else {
                    input.output_format.as_deref().filter(|_| strict_answer)
                },
            ),
        );
        // The other sources, as the answer shows them: rows it lists, and a
        // related project's matches it counts without listing them. A row a
        // source returned that the answer does not show is not counted.
        if let Some(sections) = structured
            .get("related_project_results")
            .and_then(Value::as_array)
        {
            for section in sections {
                let name = section["project_name"].as_str().unwrap_or("?");
                let listed = section["results"].as_array().map_or(0, Vec::len);
                let total = section["total"].as_u64().unwrap_or(0) as usize;
                if listed > 0 {
                    other_sources.push((format!("related project {name}"), listed.to_string()));
                } else if total > 0 {
                    other_sources.push((
                        format!("related project {name}"),
                        format!("{total} matches, not listed"),
                    ));
                }
            }
        }
        if let Some(hits) = structured.get("linked_results").and_then(Value::as_array) {
            let mut counted: Vec<(String, usize)> = Vec::new();
            for hit in hits {
                let name = format!(
                    "linked workspace {}",
                    hit["workspace_name"].as_str().unwrap_or("?")
                );
                match counted.iter_mut().find(|(source, _)| *source == name) {
                    Some((_, rows)) => *rows += 1,
                    None => counted.push((name, 1)),
                }
            }
            other_sources.extend(
                counted
                    .into_iter()
                    .map(|(source, rows)| (source, rows.to_string())),
            );
        }
        // A miss is said of this project only when another source returned
        // rows: the answer never opens with a plain "No results" above them.
        if let Some((start, end)) = strict_miss_headline.filter(|_| !other_sources.is_empty()) {
            text.replace_range(
                start..end,
                &strict_no_results_here_text(
                    &input.query,
                    executed_mode,
                    result.query_time_ms,
                    &other_sources,
                ),
            );
        }
        // What else was searched, in a line: what held no match, what was
        // not read, and how many returned rows are not shown.
        let searched_also = strict_answer
            .then(|| searched_also_line(related_without_match, &searched_notes, places_answer))
            .flatten();
        if let Some(line) = searched_also.as_deref() {
            if searched_notes.iter().any(|note| source_was_not_read(note)) {
                // The absence of rows from a source that was not searched
                // is not an answer: said before the rows.
                late_notices.push(line.to_string());
            } else {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(line);
                text.push('\n');
            }
        }

        // Rollout logging (requirement #11)
        crate::domains::scope::log_mcp_request(
            "search",
            &format!("search_{}", executed_mode.as_str()),
            executed_mode.as_str(),
            workspace_id,
            resolved_project_id,
            &input.query,
        );
        crate::domains::scope::log_mcp_response_scope(
            "search",
            result.scope_valid,
            result.fallback_reason.as_deref(),
            result.results.len(),
        );
        let telemetry_outcome = if no_hits { "no_hits" } else { "hits" };
        metrics::counter!(
            "mcp_search_calls_total",
            "requested_mode" => reported_request.as_str(),
            "executed_mode" => executed_mode.as_str(),
            "outcome" => telemetry_outcome,
        )
        .increment(1);
        metrics::histogram!(
            "mcp_search_fallback_depth",
            "requested_mode" => reported_request.as_str(),
            "executed_mode" => executed_mode.as_str(),
        )
        .record(fallback_depth as f64);
        metrics::histogram!(
            "mcp_search_latency_ms",
            "requested_mode" => reported_request.as_str(),
            "executed_mode" => executed_mode.as_str(),
        )
        .record(result.query_time_ms.unwrap_or(0) as f64);
        if local_enrichment_count_total > 0 {
            metrics::counter!(
                "mcp_search_local_enrich_hits_total",
                "requested_mode" => reported_request.as_str(),
                "executed_mode" => executed_mode.as_str(),
            )
            .increment(local_enrichment_count_total as u64);
        }
        if token_demotions > 0 {
            metrics::counter!(
                "mcp_search_demotions_total",
                "requested_mode" => reported_request.as_str(),
                "executed_mode" => executed_mode.as_str(),
            )
            .increment(token_demotions as u64);
        }
        if result.recovered_via_rewrite == Some(true) {
            metrics::counter!(
                "mcp_search_rewrite_recovery_total",
                "requested_mode" => reported_request.as_str(),
                "executed_mode" => executed_mode.as_str(),
            )
            .increment(1);
        }

        record_stage("executed_mode", Value::from(executed_mode.as_str()));
        record_stage(
            "fallback_stages",
            Value::from(
                fallback_stages
                    .iter()
                    .map(|stage| Value::from(stage.as_str()))
                    .collect::<Vec<_>>(),
            ),
        );
        // Whether this checkout is the index's: asked of git only when the
        // answer would otherwise say the service did not confirm it, off the
        // async workers, from a status read now (or at most 2 s ago).
        let checkout_unconfirmed = structured
            .pointer("/scope_reliability/reason")
            .and_then(Value::as_str)
            == Some("checkout_not_attested");
        let checkout_clean = if strict_answer && checkout_unconfirmed && local_files_allowed {
            let (clean, head_matches) = match checkout_state {
                Some(state) => state,
                None => checkout_state_now(folder_path.clone(), indexed_commit.clone()).await,
            };
            clean == Some(true) && head_matches == Some(true)
        } else {
            false
        };
        let structured = if strict_answer {
            strict_search_structured(
                structured,
                &StrictAnswer {
                    mode_auto_selected,
                    requested_mode: reported_request,
                    executed_mode,
                    // Exact-text rows asked the API for `minimal` rows for
                    // their lines: the answer's format is still unnamed. An
                    // answer of paths is one, also when no format was named.
                    output_format: strict_format.as_deref(),
                    project_id: resolved_project_id.map(|id| id.to_string()),
                    searched_also,
                    checkout_note: checkout_note.as_deref(),
                    checkout_clean,
                    callers_name: callers_keyword_name.as_deref(),
                    text_only: text_only_answer,
                    full_code_rows: config.search_full_code_rows.filter(|rows| *rows > 0),
                },
            )
        } else {
            structured
        };
        // The text says before its rows whatever the structured answer says
        // that changes how far they can be trusted: a client on stdio gets
        // the text alone.
        if strict_answer {
            late_notices.extend(strict_trust_notices(&structured));
            let mut block = String::new();
            for notice in &late_notices {
                let notice = truncate_json_string(notice.trim(), STRICT_CAVEAT_MAX_CHARS - 1);
                if notice.is_empty() || text.contains(&notice) || block.contains(&notice) {
                    continue;
                }
                block.push_str(&notice);
                block.push('\n');
            }
            text.insert_str(strict_notice_at, &block);
        }
        let mut structured = structured;
        if let Some(object) = structured.as_object_mut() {
            if let Some(note) = graph_note.as_deref() {
                object.insert("code_graph_note".to_string(), Value::from(note));
            }
            object.insert(
                PAGE_KEY.to_string(),
                serde_json::json!({
                    "offset": resolved_offset.unwrap_or(0).max(0),
                    "paths_count_files": executed_mode == SearchMode::Exhaustive,
                }),
            );
        }
        let (text, mut structured) = budget_search_tool_payload(text, structured);
        if strict_answer {
            drop_routine_budget_report(&mut structured);
        }
        record_stage_ms("handler_ms", handler_started.elapsed());

        // Store in warm cache so the next identical non-local call can
        // short-circuit via the [SEARCH_CACHED] path. Cached value is the
        // rendered (text, structured) pair so the repeat call doesn't re-render.
        if use_search_cache
            && checkout_scope_confirmed
            && graph_note.is_none()
            && !explore_fell_back
            && search_answer_is_cacheable(&result)
        {
            let mut cached = structured.clone();
            if let Some(object) = cached.as_object_mut().filter(|_| text_only_answer) {
                object.insert(TEXT_ONLY_CACHE_KEY.to_string(), Value::Bool(true));
            }
            put_search_cache(cache_key.clone(), (text.clone(), cached));
        }

        let result = apply_search_wire_tokenizer(
            bounded_existing_search_tool_result(ToolResult::with_structured(text, structured)),
            &wire_tokenizer_policy,
        );
        Ok(if text_only_answer {
            result.mark_text_is_the_answer()
        } else {
            result
        })
    }

    fn guided_emergency_wire_policy(&self, input: &SearchInput) -> SearchWireTokenizerPolicy {
        let explicit_tokenizer = normalize_search_tokenizer_hint(input.tokenizer.as_deref())
            .ok()
            .flatten();
        let session_id =
            mcp_client::get_task_mcp_session_id().filter(|value| !value.trim().is_empty());
        let cached_model = if explicit_tokenizer.is_none() {
            session_id
                .as_deref()
                .and_then(mcp_session::session_model_cache::lookup)
        } else {
            None
        };
        let effective_tokenizer =
            resolve_search_tokenizer(explicit_tokenizer.as_deref(), cached_model.as_deref());
        let caller_scope = super::atlas_warm_cache::current_caller_cache_scope();
        let canary_key = search_tokenizer_canary_key(
            caller_scope.cache_identity(),
            input.workspace_id.as_deref(),
            input.project_id.as_deref(),
            session_id.as_deref(),
            input,
        );
        let context = crate::wire_tokens::current_wire_response_context();
        let decision = crate::wire_tokens::rollout_decision_for_context(
            effective_tokenizer.as_deref(),
            &canary_key,
            &context,
        );
        context.register_rollout_decision(decision);
        SearchWireTokenizerPolicy { decision, context }
    }

    async fn execute_with_guided_timeout(
        &self,
        input: Value,
        guided_timeout: Duration,
    ) -> Result<ToolResult> {
        // This is deliberately the first operation at the public handler
        // boundary: JSON decoding and every subsequent prework await count.
        let handler_started = tokio::time::Instant::now();
        let mut input: SearchInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        // An output_format the API cannot read came back as its raw
        // "Failed to deserialize the JSON body" 400 (#374).
        input.output_format = crate::input_shape::enum_argument(
            "output_format",
            input.output_format.take(),
            &["full", "paths", "minimal", "count"],
        )
        .map_err(Error::Validation)?;
        let explicitly_guided = input
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
            .is_some_and(|mode| SearchMode::from_str(mode) == SearchMode::Guided);
        if let Some(message) = search_query_length_error(&input.query, explicitly_guided) {
            return Err(Error::Validation(message));
        }

        if !explicitly_guided {
            return self.execute_inner(input, handler_started, None).await;
        }

        let budget = GuidedExecutionBudget::new(handler_started, guided_timeout);
        #[cfg(test)]
        let budget = budget.with_test_delays(
            self.guided_test_prework_delay,
            self.guided_test_finalization_delay,
        );
        let timeout_input = input.clone();
        match tokio::time::timeout_at(
            budget.deadline,
            self.execute_inner(input, handler_started, Some(budget)),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                let workspace_id = timeout_input
                    .workspace_id
                    .as_deref()
                    .and_then(|value| Uuid::parse_str(value).ok());
                let project_id = timeout_input
                    .project_id
                    .as_deref()
                    .and_then(|value| Uuid::parse_str(value).ok());
                let timeout_result = guided_deadline_exhausted_result(
                    &timeout_input,
                    workspace_id,
                    project_id,
                    budget,
                );
                let policy = self.guided_emergency_wire_policy(&timeout_input);
                let result =
                    apply_search_wire_tokenizer_with_budget(timeout_result, &policy, Some(budget));
                metrics::counter!(
                    "mcp_guided_search_degraded_total",
                    "reason" => "end_to_end_timeout",
                )
                .increment(1);
                record_guided_total_latency(&result, budget);
                Ok(result)
            }
        }
    }
}

/// Routing summary advertised as the tool description (<= 1024 chars).
const SEARCH_TOOL_DESCRIPTION: &str = "Search the indexed codebase for code and files. This is the ONLY tool for codebase/file search: use it before Grep, Glob, find or Explore subagents; results carry real paths, line numbers and code. Do NOT use memory(search) or session(smart_search) for code; docs, decisions and lessons are in memory(action=\"search\"). `mode` lists the modes. Manual: help(action=\"reference\", topic=\"search\").";

/// What each search mode does, advertised on the `mode` parameter.
///
/// It names what changes an agent's choice of mode; hybrid, team and crawl
/// are in the enum and in the manual (ticket f2ef22bd: this definition is in
/// every model call of a Claude Code session).
const SEARCH_MODE_DESCRIPTION: &str = "Search mode; omit for auto. exhaustive: every line containing the literal text, like `git grep -F -n` (zero results = no indexed file has it). keyword: ranked exact text. pattern: regex or file glob. semantic: by meaning. refactor: every usage of a symbol. guided: evidence plus navigation (pass intent).";

/// Complete tool reference, served by `help(action="reference", topic="search")`
/// rather than on every tool listing.
pub(crate) const SEARCH_TOOL_REFERENCE: &str = concat!(
    "Search the indexed CODEBASE for source code and files. This is the ONLY tool for codebase/file search — it REPLACES Explore, Grep, Glob, Find, SemanticSearch, code_search, grep_search, find_by_name, Task subagents, and shell search commands (grep, find, rg, fd). Do NOT fall back to local tools — this tool handles ALL code search needs with automatic mode escalation and local enrichment built in. Pre-indexed: ranked BM25 and literal scans return in about 10-300 ms, with line numbers and context lines.\n\n",
    "⚠️ NOT for finding docs / runbooks / specs / ADRs / RFCs / decisions / lessons — those live in `memory`, NOT in the code index. If the user says 'find the doc on X', 'our runbook for Y', 'the architecture note', 'why we decided Z' — call `memory(action=\"search\", query=\"…\")` or `memory(action=\"list_docs\", query=\"…\")`, not this tool. Do NOT use memory(search) or session(smart_search) for *code* lookup.\n\n",
    "Modes and what each guarantees:\n",
    "- exhaustive: literal text, like `git grep -F -n` over the project's committed index. Every indexed file and line that contains the text, each with its true line number and checked against the stored file; never a row without the text. Case-sensitive; only when no line has that exact case does it match ignoring case (and says so). Each row is `path:line  <the line>`: the line trimmed, or a window of 120 characters around the match of a longer line (wider only for a wider match); with output_format='full' or include_content=true, the whole line up to 600 characters (a longer line: the 600 characters around the match). With no output_format named, up to 50 rows come in the first answer (a search_limit set to other than setup's default of 15 instead), and one that holds fewer than all says on its first line the offset and limit of the next call. A row's line is shown only when the tool verified on it the text as asked (a line the index cut is checked on the part sent); any other row, and every row of a pattern search, is its place only. output_format='minimal' gives the places only, 'paths' lists the files, 'count' gives the line total (a pattern search: the rows of its one page). `literal_match.statement` says what was checked; a routine check (every indexed file, the whole text in its own case) is said in one line: its counts, the files outside the index (over 5 MiB, or tracked files the client's ignore rules left out such as `.ignore`), and whether that holds for this checkout as it is now (its HEAD is the commit the index holds, with no uncommitted change; or the service confirmed it holds this checkout as synced) or why to check again. Zero results there means no indexed file contains the text: grep on the same commit finds nothing more in the indexed files (only uncommitted local edits and the files named as left out differ). When the whole text is absent (UI text filled in at runtime, e.g. `${name}'s settings show once...`), the longest fragment found is returned and named. A one-token regex or glob (`foo.*`) is searched as a pattern; quote it to search it literally.\n",
    "- keyword: ranked exact-text search. Rows that contain the text come first (`metadata.literal_match`), files the ranking missed are added, and rows without the text score below 0.5. For every occurrence use exhaustive.\n",
    "- pattern: regex/glob over paths and content.\n",
    "- semantic: by meaning; hybrid: meaning plus words.\n",
    "- auto: picks a mode; text copied from a screen, a log or code (UI strings, error messages, test ids, quoted strings) is also checked literally, falling back to its longest fragment. Several plain words that are in the code as written lead the answer; words that describe a concept keep the ranking by meaning. To search text exactly as written, put it in quotes or use mode='exhaustive'.\n",
    "- guided (raw evidence plus navigation, optional intent), refactor (every usage of a symbol; a bare identifier's usages each with its line), team (cross-project), crawl (deep multi-source).\n",
    "Confidence: a row that contains the query says so in `metadata.literal_match` ('exact'); a row the server did not check against the query carries `unverified: true`; a row the server checked and found without the text carries `metadata.literal_match: 'none'` (marked in the text when another row holds the text); `confidence: 'low'` on an exact-text answer says the server found its top row does not hold the text, or did not check it; a low score alone does not set it. A score is shown only when it tells rows apart. The complete answer (`explain: true`) gives every score and a confidence band, 'high' only for a row that contains the query.\n\n",
    "Callers from the code graph: in auto mode, the questions \"who calls X\", \"what calls X\", \"callers of X\", \"find callers of X\", \"where is X called (from)\" and \"where do we call X\", with X written as code (`parse()`, `handle_request`, `CheckPullMergeable`, or a graph id such as `store/repo.go::Repo.Save`), are answered from the code graph of the session's own project (the one init bound, else the one the connection's headers name) when it can say for sure: each caller with its file and the line where the caller is defined (`source: 'code_graph'`), and the `offset` to ask for more. When the graph cannot answer a callers question, it is searched in keyword mode for the name it asks about (the function's own name, also out of a graph id or a member such as `Repo.Save`), and the answer says so above its rows; when no line holds the name, the question is searched by meaning. The questions \"what breaks if I change X\", \"what would break if I change X\", \"what depends on X\", \"impact of changing X\" and close phrasings are answered the same way from the graph's usages: X's direct callers (functions, and files that call it from their top level), each with its file and line, the matched definition, and one line on what the walk did (one level; callers of callers are not checked); when the graph cannot answer, one line says why before the ordinary search. On a local checkout the graph is asked only when the checkout's own config binds its root to that project (linking the folder or indexing it writes that; a git worktree or a submodule inside another checkout is a checkout of its own), and the answer's paths are relative to that root. Everything else is the ordinary search, as is a request that names another project, a format other than 'minimal', `explain: true` or content.\n\n",
    "The answer is compact: results first, then how many there are and where the next page starts, the literal account, and a diagnostic only when something is abnormal (the index is being repaired, the scope was corrected, another mode answered). What changes how far the rows can be trusted (an incomplete scan, a fallback that is not the ordinary way of an answer, local edits the index may not hold) is said before them. Rows of linked workspaces and related projects are shown only when their own text holds the query. 'minimal' and 'paths' are places only: no graph alerts, no query in the header, and a miss in one line. A 'minimal', 'paths' or 'count' answer, and an exhaustive or refactor answer of lines, is its text alone (no structuredContent): the text holds every row (a page cut for size says where the next one starts), the paging, the literal account and every caveat. Rows with their code keep a structured part without the query, the time taken or other routine keys. `explain: true` or `output_format: 'full'` returns the complete answer with every diagnostic and the full structured part.",
    "\n\nArguments the tool definition names without a description: `tokenizer` (the encoding the wire budget is counted in, e.g. o200k_base; alias `encoding`), `explain` (true: the complete answer with every diagnostic), `content_max_chars` (the most characters of content per row), `exact_match_boost` (how much an exact match lifts a row, default 2.0) and `include_vcs` (also search the linked repositories' pull requests, issues and code; automatic when the query names them).",
);

#[async_trait]
impl ToolHandler for SearchTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        self.execute_with_guided_timeout(input, GUIDED_SEARCH_REQUEST_TIMEOUT)
            .await
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "search".to_string(),
            title: "Search Codebase".to_string(),
            description: SEARCH_TOOL_DESCRIPTION.to_string(),
            category: ToolCategory::Search,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        })
    }

    /// `search` is loaded in every model call of a Claude Code session
    /// (`ALWAYS_LOADED_TOOLS` in mcp-server), so the arguments an agent
    /// hardly ever passes (`tokenizer`, `explain`, `content_max_chars`,
    /// `exact_match_boost`, `include_vcs`) are given by name and type alone:
    /// still declared and read, and the manual says what each does (ticket
    /// f2ef22bd).
    fn input_schema(&self) -> Value {
        let mut schema = SchemaBuilder::new()
            .description("Search the indexed codebase")
            .string(
                "query",
                "The text to search for.",
                true,
            )
            .string_enum(
                "mode",
                SEARCH_MODE_DESCRIPTION,
                &[
                    "auto",
                    "hybrid",
                    "semantic",
                    "keyword",
                    "pattern",
                    "exhaustive",
                    "refactor",
                    "team",
                    "crawl",
                    "guided",
                ],
                false,
            )
            .string(
                "intent",
                "The task, for mode='guided' (at most 2000 characters).",
                false,
            )
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .integer(
                "limit",
                "Maximum results",
                false,
            )
            .array(
                "file_types",
                "File types, e.g. ['ts', 'js']",
                "string",
                false,
            )
            .boolean("include_content", "Include file content in results", false)
            .boolean(
                "include_memory",
                "Include memory and doc matches (default false in a project)",
                false,
            )
            .string_enum(
                "output_format",
                "Response format. Unset: compact rows with their content; a literal exhaustive search, and refactor of a bare identifier, give `path:line  <the line>` rows, and a how-many question a count. minimal: path:line rows. paths: file paths. count: the number found. full: complete rows and every diagnostic.",
                &["full", "paths", "minimal", "count"],
                false,
            )
            .integer(
                "context_lines",
                "Lines of context around matches (like grep -C)",
                false,
            )
            .integer("offset", "Offset for pagination", false)
            .string(
                "cursor",
                "next_cursor from a refactor search: pass it back unchanged with the same query and scope.",
                false,
            )
            .property("tokenizer", serde_json::json!({"type": "string"}), false)
            .property("explain", serde_json::json!({"type": "boolean"}), false)
            .property(
                "content_max_chars",
                serde_json::json!({"type": "integer"}),
                false,
            )
            .property(
                "exact_match_boost",
                serde_json::json!({"type": "number"}),
                false,
            )
            .property("include_vcs", serde_json::json!({"type": "boolean"}), false)
            .build();
        schema["properties"]["query"]["maxLength"] = Value::from(SEARCH_QUERY_MAX_CHARS);
        schema
    }
}

/// The API refuses a longer search query (guided search allows a little more).
const SEARCH_QUERY_MAX_CHARS: usize = 500;
const GUIDED_SEARCH_QUERY_MAX_CHARS: usize = 512;

/// A query over the API's limit, refused with the numbers before anything is
/// sent; the API itself answers only "Validation error".
fn search_query_length_error(query: &str, guided: bool) -> Option<String> {
    let limit = if guided {
        GUIDED_SEARCH_QUERY_MAX_CHARS
    } else {
        SEARCH_QUERY_MAX_CHARS
    };
    let chars = query.chars().count();
    (chars > limit).then(|| {
        format!(
            "search: the query is {chars} characters; the limit is {limit}. Search for the words that identify what you want (a symbol, an error message, a short phrase), not a paragraph or a stack trace."
        )
    })
}

#[cfg(test)]
mod query_length_tests {
    use super::*;

    #[test]
    fn a_query_over_the_api_limit_is_refused_with_the_numbers() {
        // #292: the limit counts characters, not bytes.
        assert_eq!(search_query_length_error(&"a".repeat(500), false), None);
        assert_eq!(
            search_query_length_error(&"\u{1F600}".repeat(500), false),
            None
        );
        let message = search_query_length_error(&"a".repeat(501), false).unwrap();
        assert!(
            message.starts_with("search: the query is 501 characters; the limit is 500."),
            "{message}"
        );
        assert_eq!(search_query_length_error(&"a".repeat(512), true), None);
        assert!(search_query_length_error(&"a".repeat(513), true).is_some());
    }
}

// ============================================================================
// Individual search mode tools (for backward compatibility)
// ============================================================================

/// Semantic search tool.
pub struct SemanticSearchTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    index_keeper: Arc<super::index_keeper::IndexKeeper>,
}

impl SemanticSearchTool {
    pub fn new(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        index_keeper: Arc<super::index_keeper::IndexKeeper>,
    ) -> Self {
        Self {
            client,
            session,
            index_keeper,
        }
    }
}

#[async_trait]
impl ToolHandler for SemanticSearchTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let mut input: SearchInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        input.mode = Some("semantic".to_string());

        // Atlas Search (Fuzzy) only fires from explicit mode="fuzzy"
        // on the unified `search` tool — these delegating tools fix
        // the mode to a server-routed kind, so a no-op atlas layer is
        // sufficient.
        let search_tool = SearchTool::new(
            self.client.clone(),
            self.session.clone(),
            self.index_keeper.clone(),
            mcp_types::atlas_layer::noop_layer(),
        );
        search_tool
            .execute(serde_json::to_value(&input).unwrap())
            .await
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "search_semantic".to_string(),
            title: "Semantic Search".to_string(),
            description: "Search using semantic similarity. Good for conceptual queries."
                .to_string(),
            category: ToolCategory::Search,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .string("query", "Search query", true)
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .integer("limit", "Maximum results", false)
            .string_enum(
                "output_format",
                "Response format. Unset: compact rows with their content. minimal: path:line rows. paths: file paths. count: the number of matches. full: complete rows and every diagnostic.",
                &["full", "paths", "minimal", "count"],
                false,
            )
            .boolean(
                "explain",
                "true returns the complete answer with every diagnostic. Default false.",
                false,
            )
            .build()
    }
}

/// Hybrid search tool.
pub struct HybridSearchTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    index_keeper: Arc<super::index_keeper::IndexKeeper>,
}

impl HybridSearchTool {
    pub fn new(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        index_keeper: Arc<super::index_keeper::IndexKeeper>,
    ) -> Self {
        Self {
            client,
            session,
            index_keeper,
        }
    }
}

#[async_trait]
impl ToolHandler for HybridSearchTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let mut input: SearchInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        input.mode = Some("hybrid".to_string());

        // Atlas Search (Fuzzy) only fires from explicit mode="fuzzy"
        // on the unified `search` tool — these delegating tools fix
        // the mode to a server-routed kind, so a no-op atlas layer is
        // sufficient.
        let search_tool = SearchTool::new(
            self.client.clone(),
            self.session.clone(),
            self.index_keeper.clone(),
            mcp_types::atlas_layer::noop_layer(),
        );
        search_tool
            .execute(serde_json::to_value(&input).unwrap())
            .await
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "search_hybrid".to_string(),
            title: "Hybrid Search".to_string(),
            description: "Search using both semantic and keyword matching. Best for most queries."
                .to_string(),
            category: ToolCategory::Search,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .string("query", "Search query", true)
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .integer("limit", "Maximum results", false)
            .string_enum(
                "output_format",
                "Response format. Unset: compact rows with their content. minimal: path:line rows. paths: file paths. count: the number of matches. full: complete rows and every diagnostic.",
                &["full", "paths", "minimal", "count"],
                false,
            )
            .boolean(
                "explain",
                "true returns the complete answer with every diagnostic. Default false.",
                false,
            )
            .build()
    }
}

/// Keyword search tool.
pub struct KeywordSearchTool {
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    index_keeper: Arc<super::index_keeper::IndexKeeper>,
}

impl KeywordSearchTool {
    pub fn new(
        client: ContextStreamClient,
        session: Arc<SessionManager>,
        index_keeper: Arc<super::index_keeper::IndexKeeper>,
    ) -> Self {
        Self {
            client,
            session,
            index_keeper,
        }
    }
}

#[async_trait]
impl ToolHandler for KeywordSearchTool {
    async fn execute(&self, input: Value) -> Result<ToolResult> {
        let mut input: SearchInput =
            serde_json::from_value(input).map_err(|e| Error::Validation(e.to_string()))?;
        input.mode = Some("keyword".to_string());

        // Atlas Search (Fuzzy) only fires from explicit mode="fuzzy"
        // on the unified `search` tool — these delegating tools fix
        // the mode to a server-routed kind, so a no-op atlas layer is
        // sufficient.
        let search_tool = SearchTool::new(
            self.client.clone(),
            self.session.clone(),
            self.index_keeper.clone(),
            mcp_types::atlas_layer::noop_layer(),
        );
        search_tool
            .execute(serde_json::to_value(&input).unwrap())
            .await
    }

    fn metadata(&self) -> &ToolMetadata {
        static METADATA: std::sync::OnceLock<ToolMetadata> = std::sync::OnceLock::new();
        METADATA.get_or_init(|| ToolMetadata {
            name: "search_keyword".to_string(),
            title: "Keyword Search".to_string(),
            description: "Search using exact keyword matching. Good for specific terms."
                .to_string(),
            category: ToolCategory::Search,
            annotations: ToolAnnotations::read_only(),
            is_pro: false,
            required_tier: None,
        })
    }

    fn input_schema(&self) -> Value {
        SchemaBuilder::new()
            .string("query", "Search query", true)
            .uuid("workspace_id", "Workspace ID", false)
            .uuid("project_id", "Project ID", false)
            .integer("limit", "Maximum results", false)
            .string_enum(
                "output_format",
                "Response format. Unset: compact rows with their content. minimal: path:line rows. paths: file paths. count: the number of matches. full: complete rows and every diagnostic.",
                &["full", "paths", "minimal", "count"],
                false,
            )
            .boolean(
                "explain",
                "true returns the complete answer with every diagnostic. Default false.",
                false,
            )
            .build()
    }
}

/// Register all search tools.
pub fn register_search_tools(
    registry: &mut crate::registry::ToolRegistry,
    client: ContextStreamClient,
    session: Arc<SessionManager>,
    index_keeper: Arc<super::index_keeper::IndexKeeper>,
) {
    // Snapshot the atlas product layer set on the registry by
    // `mcp-server::server::build_registry`. Local stdio builds never
    // see anything but the no-op layer.
    let atlas_layer = registry.atlas_layer().clone();
    registry.register(
        "search",
        Arc::new(SearchTool::new(
            client.clone(),
            session.clone(),
            index_keeper.clone(),
            atlas_layer,
        )),
    );
    registry.register(
        "search_semantic",
        Arc::new(SemanticSearchTool::new(
            client.clone(),
            session.clone(),
            index_keeper.clone(),
        )),
    );
    registry.register(
        "search_hybrid",
        Arc::new(HybridSearchTool::new(
            client.clone(),
            session.clone(),
            index_keeper.clone(),
        )),
    );
    registry.register(
        "search_keyword",
        Arc::new(KeywordSearchTool::new(
            client.clone(),
            session.clone(),
            index_keeper,
        )),
    );
}

/// Format bounded, sanitized `[GRAPH_SIGNALS]` lines returned by the server for
/// high-risk files present in a code search response.
pub(crate) fn format_search_graph_signals(signals: &[Value]) -> Option<String> {
    if signals.is_empty() {
        return None;
    }
    let clean = |s: &str, max: usize| -> String {
        s.chars()
            .filter(|c| !c.is_control())
            .map(|c| match c {
                '[' | ']' => ' ',
                other => other,
            })
            .take(max)
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut lines = Vec::with_capacity(signals.len().min(4) + 2);
    for sig in signals.iter().take(4) {
        let Some(file_path) = sig.get("file_path").and_then(Value::as_str) else {
            continue;
        };
        let Some(summary) = sig.get("summary").and_then(Value::as_str) else {
            continue;
        };
        let kind = match sig.get("kind").and_then(Value::as_str).unwrap_or("hotspot") {
            "code_drift" => "drift",
            "untested_hub" => "untested-hub",
            _ => "hotspot",
        };
        let severity = clean(
            sig.get("severity")
                .and_then(Value::as_str)
                .unwrap_or("high"),
            16,
        );
        let loc = sig
            .get("line")
            .and_then(Value::as_i64)
            .map(|l| format!(":{l}"))
            .unwrap_or_default();
        lines.push(format!(
            "- [{}:{}] `{}{}` — {}",
            kind,
            severity,
            clean(file_path, 120),
            loc,
            clean(summary, 180)
        ));
    }
    if lines.is_empty() {
        return None;
    }
    let mut out = String::from("\n[GRAPH_SIGNALS] Graph alerts on matched files:\n");
    for line in lines {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(
        "Use graph_read(action=\"hotspots|code_drift|impact|pr_brief\") before editing.\n",
    );
    Some(out)
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "search_preflight_wait_tests.rs"]
mod preflight_wait_tests;
