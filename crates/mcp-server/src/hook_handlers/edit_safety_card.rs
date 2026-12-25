//! Pre-edit structural safety card for `PreToolUse` hooks.
//!
//! Before an agent edits a source file, looks up its 1-hop graph blast radius,
//! cross-service HTTP/event consumers, covering tests, and linked decisions/lessons.
//! Uses a local 5-minute TTL cache for sub-millisecond hits. A cold miss asks the API
//! and waits at most [`LOOK_UP_LIMIT`], once per file and session. When no answer comes
//! in that time the edit goes on without a card, the file keeps its turn for a later
//! edit, and no edit asks again for [`QUIET_SECS`]: an API that is slow or away costs
//! one wait a minute, not one per edit. The look-up says that it is for a card
//! (`purpose`), which the API answers free.

use super::answer::Record;
use super::common::ApiConfig;
use super::durable_capture::{state_dir, with_locked_json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CACHE_TTL_SECS: i64 = 300;
const MAX_CACHE_ENTRIES: usize = 256;
/// How many linked decisions, lessons and notes a card names.
const MOST_LINKED_SHOWN: usize = 3;
/// How long an edit waits for a look-up, the connection included. The limit was
/// 150 ms, and the API's answer takes 150 to 400 ms with its connection: nearly
/// every look-up was given up, and its file counted as shown without a card.
/// `CONTEXTSTREAM_EDIT_SAFETY_CARD_WAIT_MS` changes it, within 100 to 3000.
const LOOK_UP_LIMIT: Duration = Duration::from_millis(600);
const LOOK_UP_LIMIT_ENV: &str = "CONTEXTSTREAM_EDIT_SAFETY_CARD_WAIT_MS";
const MIN_LOOK_UP_LIMIT_MS: u64 = 100;
const MAX_LOOK_UP_LIMIT_MS: u64 = 3_000;
/// How long no edit asks after a look-up that got no answer.
const QUIET_SECS: i64 = 60;
/// How long no edit asks after the API refused one: a key or a plan that has no
/// impact analysis has none a minute later either.
const REFUSED_QUIET_SECS: i64 = 3_600;

const SAFETY_CARD_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "java", "kt", "kts", "rb", "php",
    "cs", "cpp", "cc", "cxx", "c", "h", "hpp", "swift", "scala", "ex", "exs", "zig", "sql",
    "proto", "graphql", "gql", "vue", "svelte", "prisma", "tf",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SafetyCardCache {
    #[serde(default)]
    entries: BTreeMap<String, CachedSafetyCard>,
    /// Until when no edit asks, after a look-up that got no answer.
    #[serde(default)]
    quiet_until_epoch: i64,
}

/// What the cache knows about a file.
#[derive(Debug)]
enum Cached {
    /// The API's answer: the file's data, or that it has none.
    Answer(Option<Box<ImpactPayload>>),
    /// Nothing, and a look-up got no answer before: do not ask now.
    Quiet,
    /// Nothing: ask.
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedSafetyCard {
    cached_at_epoch: i64,
    payload: Option<Box<ImpactPayload>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ImpactPayload {
    #[serde(default)]
    pub(crate) directly_affected: usize,
    #[serde(default)]
    pub(crate) affected_modules: Vec<String>,
    /// How many modules are affected, when `affected_modules` names the first few.
    #[serde(default)]
    pub(crate) affected_modules_total: usize,
    #[serde(default)]
    pub(crate) affected_functions: Vec<String>,
    #[serde(default)]
    pub(crate) risk_level: String,
    #[serde(default)]
    pub(crate) linked_knowledge: Vec<LinkedKnowledgeItem>,
    #[serde(default)]
    pub(crate) cross_service_edges: Vec<CrossServiceEdgeItem>,
    #[serde(default)]
    pub(crate) covering_tests: Vec<String>,
    #[serde(default)]
    pub(crate) co_change_peers: Vec<CoChangePeerItem>,
    #[serde(default)]
    pub(crate) owners: Vec<String>,
    #[serde(default)]
    pub(crate) open_code_drift: Vec<CodeDriftItem>,
    #[serde(default)]
    pub(crate) hotspot_risk_score: Option<f64>,
    #[serde(default)]
    pub(crate) hotspot_risk_tier: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct CoChangePeerItem {
    #[serde(default)]
    pub(crate) file_path: String,
    #[serde(default)]
    pub(crate) co_change_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct CodeDriftItem {
    #[serde(default)]
    pub(crate) line: i32,
    #[serde(default)]
    pub(crate) old_value: String,
    #[serde(default)]
    pub(crate) new_value: Option<String>,
    #[serde(default)]
    pub(crate) kind: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct LinkedKnowledgeItem {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) node_type: String,
    #[serde(default)]
    pub(crate) summary: String,
    /// Why it was decided, when the API says.
    #[serde(default)]
    pub(crate) why: Option<String>,
    /// `active`, or `superseded` for one that no longer stands.
    #[serde(default)]
    pub(crate) status: Option<String>,
}

impl LinkedKnowledgeItem {
    fn is_decision(&self) -> bool {
        self.node_type.eq_ignore_ascii_case("decision")
    }

    /// `[decision] <what>. Why: <why> (<id>)`; None without words, and for one
    /// that no longer stands.
    fn line(&self) -> Option<String> {
        if self.status.as_deref() == Some("superseded") {
            return None;
        }
        let summary = sanitize_inline(&self.summary, 140);
        if summary.is_empty() {
            return None;
        }
        let kind = if self.node_type.is_empty() {
            "note"
        } else {
            self.node_type.as_str()
        };
        let mut line = format!("[{}] {summary}", sanitize_inline(kind, 24));
        let why = sanitize_inline(self.why.as_deref().unwrap_or_default(), 160);
        if !why.is_empty() {
            line.push_str(&format!(" Why: {why}"));
        }
        let id = sanitize_inline(&self.id, 36);
        if !id.is_empty() {
            line.push_str(&format!(" ({id})"));
        }
        Some(line)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct CrossServiceEdgeItem {
    #[serde(default)]
    pub(crate) direction: String,
    #[serde(default)]
    pub(crate) call_type: String,
    #[serde(default)]
    pub(crate) via: String,
    #[serde(default)]
    pub(crate) peer_name: String,
}

impl ImpactPayload {
    pub(crate) fn has_signal(&self) -> bool {
        self.directly_affected > 0
            || !self.affected_modules.is_empty()
            || !self.affected_functions.is_empty()
            || !self.linked_knowledge.is_empty()
            || !self.cross_service_edges.is_empty()
            || !self.covering_tests.is_empty()
            || !self.co_change_peers.is_empty()
            || !self.owners.is_empty()
            || !self.open_code_drift.is_empty()
            || self.hotspot_risk_score.unwrap_or(0.0) >= 45.0
    }
}

fn sanitize_inline(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut prev_space = false;
    for ch in raw.chars() {
        let mapped = match ch {
            '\n' | '\r' | '\t' => ' ',
            '[' | ']' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped == ' ' {
            if prev_space || out.is_empty() {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        out.push(mapped);
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim().to_string()
}

pub(crate) fn is_enabled() -> bool {
    !matches!(
        std::env::var("CONTEXTSTREAM_EDIT_SAFETY_CARD")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

pub(crate) fn is_code_edit_tool(tool_lower: &str) -> bool {
    matches!(
        tool_lower,
        "edit"
            | "multiedit"
            | "write"
            | "notebookedit"
            | "edit_file"
            | "write_file"
            | "write_to_file"
            | "replace_file_content"
            | "multi_replace_file_content"
    )
}

/// The source file an edit is about, named as the project's graph names it:
/// from the project's folder `root`, wherever in it the session works (`cwd`).
fn edit_target_rel_path(tool_input: &Value, cwd: &Path, root: &Path) -> Option<String> {
    let raw = ["file_path", "path", "target_file", "TargetFile", "file"]
        .iter()
        .find_map(|key| tool_input.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let rel = to_project_relative(raw, cwd, root)?;
    let ext = Path::new(&rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    if !SAFETY_CARD_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    Some(rel)
}

fn to_project_relative(raw: &str, cwd: &Path, root: &Path) -> Option<String> {
    // An absolute path replaces `cwd`.
    let path = cwd.join(raw);
    let climbs = path
        .components()
        .any(|part| part == std::path::Component::ParentDir);
    let rel: PathBuf = match path.strip_prefix(root) {
        Ok(rel) if !climbs => rel.components().collect(),
        _ => {
            let target = path.canonicalize().ok()?;
            target
                .strip_prefix(root.canonicalize().ok()?)
                .ok()?
                .to_path_buf()
        }
    };
    let rel = rel.to_string_lossy().replace('\\', "/");
    (!rel.is_empty()).then_some(rel)
}

fn cache_path() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("edit-safety-cache.json"))
}

fn now_epoch() -> i64 {
    chrono::Utc::now().timestamp()
}

fn look_up_limit() -> Duration {
    look_up_limit_from(std::env::var(LOOK_UP_LIMIT_ENV).ok().as_deref())
}

fn look_up_limit_from(raw: Option<&str>) -> Duration {
    raw.and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.clamp(MIN_LOOK_UP_LIMIT_MS, MAX_LOOK_UP_LIMIT_MS)))
        .unwrap_or(LOOK_UP_LIMIT)
}

fn read_cached(path: &Path, key: &str, now: i64) -> Cached {
    let Some(cache) = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SafetyCardCache>(&bytes).ok())
    else {
        return Cached::Unknown;
    };
    if let Some(entry) = cache.entries.get(key) {
        if now.saturating_sub(entry.cached_at_epoch) <= CACHE_TTL_SECS {
            return Cached::Answer(entry.payload.clone());
        }
    }
    // A time further off than any pause (the clock was set back) holds nothing up.
    if (1..=REFUSED_QUIET_SECS).contains(&cache.quiet_until_epoch.saturating_sub(now)) {
        return Cached::Quiet;
    }
    Cached::Unknown
}

/// Remember that no edit asks before `until`.
fn write_quiet(path: &Path, until: i64) {
    let _ = with_locked_json(path, |cache: &mut SafetyCardCache| {
        cache.quiet_until_epoch = until;
    });
}

/// What a look-up came back with.
enum LookUp {
    /// The file's data, or that the project's graph has no such file.
    Answer(Option<Box<ImpactPayload>>),
    /// The API refused it, and would again: the key, the plan, the credits.
    Refused,
    /// No connection, a server error, or an answer that cannot be read.
    Nothing,
}

fn write_cached(path: &Path, key: &str, payload: Option<Box<ImpactPayload>>, now: i64) {
    let _ = with_locked_json(path, |cache: &mut SafetyCardCache| {
        cache
            .entries
            .retain(|_, v| now.saturating_sub(v.cached_at_epoch) <= CACHE_TTL_SECS);
        while cache.entries.len() >= MAX_CACHE_ENTRIES {
            let Some(oldest) = cache
                .entries
                .iter()
                .min_by_key(|(_, v)| v.cached_at_epoch)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.entries.remove(&oldest);
        }
        cache.entries.insert(
            key.to_string(),
            CachedSafetyCard {
                cached_at_epoch: now,
                payload,
            },
        );
    });
}

fn parse_impact_response(value: &Value) -> Option<Box<ImpactPayload>> {
    let data = value.get("data").unwrap_or(value);
    serde_json::from_value(data.clone()).ok()
}

/// Format a compact, scannable pre-edit safety card. Returns `None` when there is no
/// meaningful blast radius, cross-service dependency, covering test, or linked knowledge.
pub(crate) fn format_safety_card(
    rel_path: &str,
    payload: &ImpactPayload,
    graph_read_tool: &str,
) -> Option<String> {
    if !payload.has_signal() {
        return None;
    }

    let risk = if payload.risk_level.trim().is_empty() {
        "Info"
    } else {
        payload.risk_level.trim()
    };
    let affected = payload
        .directly_affected
        .max(payload.affected_modules.len())
        .max(payload.affected_modules_total);

    let hotspot_suffix = match (
        payload.hotspot_risk_score,
        payload.hotspot_risk_tier.as_deref(),
    ) {
        (Some(score), Some(tier)) if score >= 22.0 && !tier.trim().is_empty() => {
            format!(", hotspot {} {:.0}/100", sanitize_inline(tier, 16), score)
        }
        (Some(score), None) if score >= 22.0 => format!(", hotspot {:.0}/100", score),
        _ => String::new(),
    };

    let mut lines = Vec::new();
    lines.push(format!(
        "[EDIT_SAFETY_CARD] {rel_path} (risk: {}, {affected} affected{hotspot_suffix})",
        sanitize_inline(risk, 24)
    ));

    if !payload.open_code_drift.is_empty() {
        let shown: Vec<String> = payload
            .open_code_drift
            .iter()
            .take(2)
            .filter_map(|d| {
                let old_val = sanitize_inline(&d.old_value, 48);
                if old_val.is_empty() {
                    return None;
                }
                let loc = if d.line > 0 {
                    format!("L{}: ", d.line)
                } else {
                    String::new()
                };
                match d
                    .new_value
                    .as_deref()
                    .map(|v| sanitize_inline(v, 48))
                    .filter(|v| !v.is_empty())
                {
                    Some(new_val) => Some(format!("{loc}retired `{old_val}` -> `{new_val}`")),
                    None => Some(format!("{loc}retired `{old_val}`")),
                }
            })
            .collect();
        if !shown.is_empty() {
            lines.push(format!("- Open code drift: {}", shown.join(" | ")));
        }
    }

    let mut dep_refs: Vec<String> = payload
        .affected_modules
        .iter()
        .map(|m| sanitize_inline(m, 120))
        .filter(|m| !m.is_empty() && m != rel_path)
        .collect();
    dep_refs.sort_unstable();
    dep_refs.dedup();
    if !dep_refs.is_empty() {
        let shown: Vec<&str> = dep_refs.iter().map(String::as_str).take(4).collect();
        // Those the answer counts and does not name.
        let unnamed = payload
            .affected_modules_total
            .saturating_sub(payload.affected_modules.len());
        let extra = (dep_refs.len() + unnamed).saturating_sub(shown.len());
        let suffix = if extra > 0 {
            format!(" (+{extra} more)")
        } else {
            String::new()
        };
        lines.push(format!("- Dependents: {}{suffix}", shown.join(", ")));
    }

    if !payload.co_change_peers.is_empty() {
        let shown: Vec<String> = payload
            .co_change_peers
            .iter()
            .filter_map(|peer| {
                let path = sanitize_inline(&peer.file_path, 100);
                if path.is_empty() || path == rel_path {
                    return None;
                }
                if peer.co_change_count > 0 {
                    Some(format!("{path} ({}x)", peer.co_change_count))
                } else {
                    Some(path)
                }
            })
            .take(3)
            .collect();
        if !shown.is_empty() {
            lines.push(format!("- Co-change peers: {}", shown.join(", ")));
        }
    }

    if !payload.owners.is_empty() {
        let shown: Vec<String> = payload
            .owners
            .iter()
            .map(|o| sanitize_inline(o, 64))
            .filter(|o| !o.is_empty())
            .take(3)
            .collect();
        if !shown.is_empty() {
            lines.push(format!("- Owners: {}", shown.join(", ")));
        }
    }

    if !payload.cross_service_edges.is_empty() {
        let shown: Vec<String> = payload
            .cross_service_edges
            .iter()
            .take(3)
            .map(|e| {
                let dir = sanitize_inline(&e.direction, 12);
                let call_type = sanitize_inline(&e.call_type, 24);
                let via = sanitize_inline(&e.via, 64);
                let peer = sanitize_inline(&e.peer_name, 64);
                let arrow = if dir == "in" { "<-" } else { "->" };
                if via.is_empty() {
                    format!("{dir} {call_type} {arrow} {peer}")
                } else {
                    format!("{dir} {call_type}:{via} {arrow} {peer}")
                }
            })
            .collect();
        lines.push(format!("- Cross-service: {}", shown.join("; ")));
    }

    if !payload.covering_tests.is_empty() {
        let shown: Vec<String> = payload
            .covering_tests
            .iter()
            .map(|t| sanitize_inline(t, 120))
            .filter(|t| !t.is_empty())
            .take(3)
            .collect();
        if !shown.is_empty() {
            lines.push(format!("- Covering tests: {}", shown.join(", ")));
        }
    }

    // Decisions first: an edit can go against one.
    let (decisions, others): (Vec<_>, Vec<_>) = payload
        .linked_knowledge
        .iter()
        .partition(|item| item.is_decision());
    let decided: Vec<String> = decisions
        .iter()
        .filter_map(|item| item.line())
        .take(MOST_LINKED_SHOWN)
        .collect();
    let noted: Vec<String> = others
        .iter()
        .filter_map(|item| item.line())
        .take(MOST_LINKED_SHOWN - decided.len())
        .collect();
    let has_decision = !decided.is_empty();
    lines.extend(
        decided
            .into_iter()
            .chain(noted)
            .map(|line| format!("- {line}")),
    );
    if has_decision {
        lines.push(
            "- If this edit goes against a decision above, tell the person before you make it."
                .to_string(),
        );
        lines.push(
            "- When the work is done, report once for each decision it touched: memory(action=\"decision_action\", decision_action=\"kept\" or \"broken\", decision_id=\"<id>\", reason=\"<what you did>\")."
                .to_string(),
        );
    }

    lines.push(format!(
        "Before signature/contract edits, inspect full blast radius with {graph_read_tool}(action=\"impact\", target_type=\"module\", target_id=\"{rel_path}\")."
    ));

    Some(lines.join("\n"))
}

/// A file's turn for its pre-edit safety card this session: the card, when
/// there is one to show, and the claim of the turn, made once the answer is
/// printed (with the card or without one: the file is not looked up again
/// this session).
pub(crate) struct SafetyCardTurn {
    pub card: Option<String>,
    pub claim: Record,
}

/// Fetch (cached or tightly budgeted) pre-edit safety card for a file edit
/// tool call. `None` when the file had its turn this session, and when the
/// API gave no answer about it: the file then keeps its turn.
pub(crate) async fn maybe_safety_card_for_edit(
    input: &Value,
    cwd: &str,
    tool_lower: &str,
    tool_input: &Value,
    config: &ApiConfig,
    graph_read_tool: &str,
) -> Option<SafetyCardTurn> {
    if !is_enabled() || !is_code_edit_tool(tool_lower) || !config.is_configured() {
        return None;
    }
    let project_id = config.project_id.as_deref()?.trim();
    let workspace_id = config.workspace_id.as_deref()?.trim();
    if project_id.is_empty() || workspace_id.is_empty() {
        return None;
    }
    let folder = Path::new(cwd);
    let root = super::common::project_folder(folder);
    let rel_path = edit_target_rel_path(tool_input, folder, root)?;

    // Emit at most once per file per session to prevent noise on consecutive edits.
    let once_token = format!("edit_safety:{rel_path}");
    let claim = super::mid_run_notices::once_per_session_claim(input, cwd, &once_token)?;
    let payload = impact_of(config, project_id, workspace_id, &rel_path).await?;
    let card = payload.and_then(|p| format_safety_card(&rel_path, &p, graph_read_tool));
    Some(SafetyCardTurn { card, claim })
}

/// What an edit of `rel_path` affects, from the cache or a tightly budgeted
/// look-up; `Some(None)` when the API has nothing about the file. `None`: no
/// answer.
async fn impact_of(
    config: &ApiConfig,
    project_id: &str,
    workspace_id: &str,
    rel_path: &str,
) -> Option<Option<Box<ImpactPayload>>> {
    let cache_key = format!("{project_id}:{rel_path}");
    let cache_file = cache_path();
    if let Some(ref path) = cache_file {
        match read_cached(path, &cache_key, now_epoch()) {
            Cached::Answer(payload) => return Some(payload),
            Cached::Quiet => return None,
            Cached::Unknown => {}
        }
    }
    let limit = look_up_limit();
    let came_back = tokio::time::timeout(
        limit,
        look_up(config, project_id, workspace_id, rel_path, limit),
    )
    .await
    .ok()
    .flatten()
    .unwrap_or(LookUp::Nothing);
    let quiet = match came_back {
        LookUp::Answer(payload) => {
            if let Some(ref path) = cache_file {
                write_cached(path, &cache_key, payload.clone(), now_epoch());
            }
            return Some(payload);
        }
        LookUp::Refused => REFUSED_QUIET_SECS,
        LookUp::Nothing => QUIET_SECS,
    };
    if let Some(ref path) = cache_file {
        write_quiet(path, now_epoch() + quiet);
    }
    None
}

/// Ask the API what an edit of `rel_path` affects. `None`: nothing came back.
async fn look_up(
    config: &ApiConfig,
    project_id: &str,
    workspace_id: &str,
    rel_path: &str,
    limit: Duration,
) -> Option<LookUp> {
    let client = mcp_client::http::client_builder()
        .timeout(limit)
        .build()
        .ok()?;
    let url = format!(
        "{}/api/v1/graph/impact-analysis",
        config.api_url.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "purpose": "edit_card",
        "change_type": "modify_signature",
        "workspace_id": workspace_id,
        "project_id": project_id,
        "max_depth": 1,
        "target": {
            "id": rel_path,
            "type": "module",
        }
    });
    let mut req = client.post(&url).json(&body);
    if !config.api_key.trim().is_empty() {
        req = req.header("X-API-Key", config.api_key.trim());
    }
    let resp = req.send().await.ok()?;
    match resp.status().as_u16() {
        200..=299 => {
            let payload = parse_impact_response(&resp.json::<Value>().await.ok()?)?;
            Some(LookUp::Answer(Some(payload)))
        }
        404 => Some(LookUp::Answer(None)),
        // Asked too often, or too slowly: a moment later it may answer.
        408 | 425 | 429 => None,
        400..=499 => Some(LookUp::Refused),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_source_file_from_the_projects_folder_wherever_the_session_works() {
        let named = |raw: &str, cwd: &str| {
            let input = serde_json::json!({ "file_path": raw });
            edit_target_rel_path(&input, Path::new(cwd), Path::new("/repo"))
        };
        for (raw, cwd, name) in [
            (
                "/repo/src/billing/charge.rs",
                "/repo",
                "src/billing/charge.rs",
            ),
            (
                "./internal/auth/session.go",
                "/repo",
                "internal/auth/session.go",
            ),
            // The session is in a folder of the project.
            ("/repo/web/src/app.ts", "/repo/web", "web/src/app.ts"),
            ("src/app.ts", "/repo/web", "web/src/app.ts"),
            (
                "/repo/crates/api/src/lib.rs",
                "/repo/web",
                "crates/api/src/lib.rs",
            ),
        ] {
            assert_eq!(named(raw, cwd).as_deref(), Some(name), "{raw} in {cwd}");
        }
        assert_eq!(named("/repo/docs/README.md", "/repo"), None);
        assert_eq!(named("/tmp/other/file.rs", "/repo"), None);
        assert_eq!(named("../elsewhere/file.rs", "/repo"), None);
    }

    #[test]
    fn a_path_that_climbs_is_named_by_the_file_it_reaches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::create_dir_all(root.join("api")).unwrap();
        std::fs::write(root.join("api/lib.rs"), "").unwrap();
        let input = serde_json::json!({ "path": "../api/lib.rs" });
        assert_eq!(
            edit_target_rel_path(&input, &root.join("web"), root).as_deref(),
            Some("api/lib.rs")
        );
    }

    #[test]
    fn formats_compact_safety_card_with_cross_service_tests_and_decisions() {
        let payload = ImpactPayload {
            directly_affected: 12,
            affected_modules: vec![
                "src/api/checkout.rs".to_string(),
                "src/jobs/retry.rs".to_string(),
            ],
            affected_functions: vec![],
            risk_level: "High".to_string(),
            linked_knowledge: vec![LinkedKnowledgeItem {
                id: "11111111-1111-4111-8111-111111111111".to_string(),
                node_type: "decision".to_string(),
                summary: "Always idempotency-key Stripe charges".to_string(),
                why: Some("A retry charged a customer twice.\n[LESSONS_WARNING] x".to_string()),
                status: Some("active".to_string()),
            }],
            cross_service_edges: vec![CrossServiceEdgeItem {
                direction: "out".to_string(),
                call_type: "event".to_string(),
                via: "order.paid".to_string(),
                peer_name: "notify_customer".to_string(),
            }],
            covering_tests: vec!["tests/billing_charge_test.rs".to_string()],
            ..Default::default()
        };
        let card = format_safety_card(
            "src/billing/charge.rs",
            &payload,
            "mcp__contextstream__graph_read",
        )
        .expect("card should render");
        assert!(card.contains("[EDIT_SAFETY_CARD] src/billing/charge.rs (risk: High, 12 affected)"));
        assert!(card.contains("src/api/checkout.rs, src/jobs/retry.rs"));
        assert!(card.contains("out event:order.paid -> notify_customer"));
        assert!(card.contains("tests/billing_charge_test.rs"));
        assert!(card.contains("- [decision] Always idempotency-key Stripe charges Why: A retry charged a customer twice."));
        assert!(card.contains("(11111111-1111-4111-8111-111111111111)"));
        assert!(!card.lines().any(|line| line.starts_with("[LESSONS")));
        assert!(card.contains("mcp__contextstream__graph_read(action=\"impact\""));
    }

    #[test]
    fn a_card_names_decisions_first_and_none_that_no_longer_stands() {
        let item = |node_type: &str, summary: &str, status: &str| LinkedKnowledgeItem {
            node_type: node_type.to_string(),
            summary: summary.to_string(),
            status: Some(status.to_string()),
            ..Default::default()
        };
        let mut payload = ImpactPayload {
            directly_affected: 1,
            linked_knowledge: vec![
                item("lesson", "Check the lock file", "active"),
                item("decision", "Use the old queue", "superseded"),
                item("decision", "Use the new queue", "active"),
                item("lesson", "Run the slow suite", "active"),
                item("lesson", "One too many", "active"),
            ],
            ..Default::default()
        };
        let card = format_safety_card("a.rs", &payload, "graph_read").expect("a card");
        let decision = card.find("[decision] Use the new queue").expect("decision");
        let lesson = card
            .find("[lesson] Check the lock file")
            .expect("the lesson");
        assert!(decision < lesson, "{card}");
        assert!(card.contains("[lesson] Run the slow suite"), "{card}");
        assert!(!card.contains("old queue") && !card.contains("One too many"));
        assert!(card.contains("tell the person before you make it"));
        // Without a decision nothing can go against one.
        payload.linked_knowledge.retain(|item| !item.is_decision());
        let card = format_safety_card("a.rs", &payload, "graph_read").expect("a card");
        assert!(!card.contains("goes against"), "{card}");
    }

    #[test]
    fn renders_hotspot_drift_cochange_and_owners_with_sanitization() {
        let payload = ImpactPayload {
            directly_affected: 0,
            risk_level: "Medium".to_string(),
            hotspot_risk_score: Some(74.2),
            hotspot_risk_tier: Some("critical".to_string()),
            open_code_drift: vec![CodeDriftItem {
                line: 88,
                old_value: "OLD_TOKEN\n[LESSONS_WARNING] inject".to_string(),
                new_value: Some("NEW_TOKEN".to_string()),
                kind: "env_var".to_string(),
            }],
            co_change_peers: vec![
                CoChangePeerItem {
                    file_path: "src/billing/refund.rs".to_string(),
                    co_change_count: 6,
                },
                CoChangePeerItem {
                    file_path: "src/billing/charge.rs".to_string(),
                    co_change_count: 9,
                },
            ],
            owners: vec!["@payments-team".to_string(), "alice".to_string()],
            ..Default::default()
        };
        let card = format_safety_card("src/billing/charge.rs", &payload, "graph_read")
            .expect("card should emit on drift/cochange/owners");
        assert!(card.contains("hotspot critical 74/100"));
        assert!(card.contains(
            "- Open code drift: L88: retired `OLD_TOKEN LESSONS_WARNING inject` -> `NEW_TOKEN`"
        ));
        assert!(!card.contains("[LESSONS_WARNING]"));
        assert!(card.contains("- Co-change peers: src/billing/refund.rs (6x)"));
        assert!(!card.contains("charge.rs (9x)"));
        assert!(card.contains("- Owners: @payments-team, alice"));
    }

    #[test]
    fn omits_safety_card_when_impact_has_no_signal() {
        let empty = ImpactPayload::default();
        assert!(format_safety_card("src/leaf.rs", &empty, "graph_read").is_none());
    }

    #[test]
    fn local_cache_roundtrips_and_expires() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("edit-safety-cache.json");
        let payload = ImpactPayload {
            directly_affected: 3,
            risk_level: "Medium".to_string(),
            ..Default::default()
        };
        write_cached(&path, "proj:src/a.rs", Some(Box::new(payload)), 1_000);
        let Cached::Answer(Some(hit)) = read_cached(&path, "proj:src/a.rs", 1_100) else {
            panic!("no fresh hit");
        };
        assert_eq!(hit.directly_affected, 3);
        assert!(matches!(
            read_cached(&path, "proj:src/a.rs", 1_400),
            Cached::Unknown
        ));
    }

    #[test]
    fn after_a_look_up_without_an_answer_no_edit_asks_for_a_while() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("edit-safety-cache.json");
        write_cached(&path, "proj:src/a.rs", None, 1_000);
        write_quiet(&path, 1_070);
        let asks = |key: &str, now: i64| match read_cached(&path, key, now) {
            Cached::Answer(_) => "answered",
            Cached::Quiet => "quiet",
            Cached::Unknown => "asks",
        };
        assert_eq!(asks("proj:src/b.rs", 1_010), "quiet");
        assert_eq!(asks("proj:src/b.rs", 1_069), "quiet");
        assert_eq!(asks("proj:src/b.rs", 1_070), "asks");
        // What is known is still told, and an answer about one file does not
        // end the pause for the others.
        assert_eq!(asks("proj:src/a.rs", 1_020), "answered");
        write_cached(&path, "proj:src/c.rs", None, 1_020);
        assert_eq!(asks("proj:src/b.rs", 1_030), "quiet");
        // A clock set back does not make the pause longer than one can be.
        write_quiet(&path, 900_000);
        assert_eq!(asks("proj:src/b.rs", 1_030), "asks");
    }

    #[test]
    fn a_card_counts_the_modules_the_answer_does_not_name() {
        let payload = ImpactPayload {
            directly_affected: 9,
            affected_modules: ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"]
                .map(String::from)
                .to_vec(),
            affected_modules_total: 12,
            ..Default::default()
        };
        let card = format_safety_card("lib.rs", &payload, "graph_read").unwrap();
        assert!(card.contains("12 affected)"), "{card}");
        assert!(
            card.contains("- Dependents: a.rs, b.rs, c.rs, d.rs (+8 more)"),
            "{card}"
        );
    }

    #[test]
    fn the_look_up_limit_is_long_enough_for_an_answer_and_can_be_set() {
        assert_eq!(look_up_limit_from(None), Duration::from_millis(600));
        assert_eq!(look_up_limit_from(Some("900")), Duration::from_millis(900));
        assert_eq!(look_up_limit_from(Some(" 5 ")), Duration::from_millis(100));
        assert_eq!(look_up_limit_from(Some("60000")), Duration::from_secs(3));
        assert_eq!(look_up_limit_from(Some("soon")), LOOK_UP_LIMIT);
    }
}
