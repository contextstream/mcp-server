//! Where one tool call spent its time, stage by stage, for the call's
//! telemetry event.
//!
//! The HTTP transport runs each tool call inside [`run_collecting_stages`];
//! a tool records its stages with [`record_stage_ms`] and [`record_stage`],
//! and the transport puts what was recorded in the `tool_call` event's
//! metadata under `stages`. Outside a collecting scope (stdio, tests, a
//! detached task) recording does nothing.
//!
//! The API requests worth timing one by one (the search endpoints and the
//! lookups around them) are stages too. For each the client records how many
//! attempts were answered and how long they took to their response headers
//! (`api_<request>_n`, `api_<request>_ms`), how long their bodies took to
//! read and parse (`api_<request>_body_ms`), and what the API says about its
//! own work in its `Server-Timing` header: every `cs-<name>;dur=<ms>` entry
//! is summed into `api_<request>_cs_<name>_ms`. A name the API adds later is
//! recorded the same way, so a new one needs no client release.
//!
//! The API names its stages with one word (`cs-retrieval`; they follow one
//! another, and with `cs-other` add up to `cs-api`) and the parts of a stage
//! with the stage first (`cs-ret-vector`; parts can overlap, so they are
//! never added up here). An event's metadata has a size limit, so a call's
//! stages are kept under [`MAX_STAGES_BYTES`]: what the tool recorded and
//! the API's stages always, then the API's parts, the longest first, for as
//! long as they fit. Parts that took no time are left out, and
//! `api_reported_dropped` counts what did not fit.
//!
//! Work a call hands to a task of its own reports into the same call when
//! its future is wrapped with [`carry_stages`]: its API requests are recorded
//! with the side's name in front (`related_api_keyword_ms`).
//!
//! Only labels and numbers belong here: stage names are fixed in code or are
//! a `cs-` name of letters, digits and dashes, and a value is a number, a
//! bool, a short label or a list of short labels, never a query, a path or
//! anything the caller typed.

use serde_json::{Map, Value};
use std::sync::{Arc, Mutex};

/// Most stages kept per call, so one event's metadata stays small.
pub const MAX_STAGES: usize = 48;
/// Most bytes of one call's stages, as JSON. The API takes at most 4096
/// bytes of metadata per telemetry event and refuses a larger one whole;
/// this leaves room for the rest of the event.
pub const MAX_STAGES_BYTES: usize = 3_200;
/// Most of the API's own stages (`cs-<word>`) and of their parts
/// (`cs-<word>-<part>`) held while a call runs, over all its requests.
const MAX_API_STAGES: usize = 96;
const MAX_API_PARTS: usize = 256;
/// Longest stage name kept.
const MAX_NAME_LEN: usize = 48;
/// Longest label kept, and most labels in a list.
const MAX_LABEL_LEN: usize = 48;
const MAX_LABELS: usize = 12;
/// Most `Server-Timing` entries read from one header line.
const MAX_SERVER_TIMING_ENTRIES: usize = 64;
/// The stage that counts what [`MAX_STAGES_BYTES`] left out.
const DROPPED_STAGE: &str = "api_reported_dropped";
/// Longest `cs-` stage name taken from a `Server-Timing` header.
const MAX_SERVER_STAGE_NAME_LEN: usize = 32;
/// Largest duration taken from a `Server-Timing` entry: one hour.
const MAX_SERVER_STAGE_MS: f64 = 3_600_000.0;

/// What the API reported about one of its stages or parts, summed over the
/// requests it is recorded under: whether a side task made them, and the
/// stage's name.
type ApiReported = std::collections::BTreeMap<(bool, String), u64>;

/// What one call has recorded so far.
#[derive(Default)]
struct Collected {
    stages: Map<String, Value>,
    api_stages: ApiReported,
    api_parts: ApiReported,
}

/// The bytes one more entry adds to a JSON object of stages.
fn entry_bytes(name: &str, ms: u64) -> usize {
    // Two quotes, a colon and a comma around the name and the number.
    name.len() + 4 + ms.to_string().len()
}

impl Collected {
    /// The call's stages for its telemetry event, within
    /// [`MAX_STAGES_BYTES`]: the tool's own, the API's stages (the call's own
    /// requests before a side task's), then the API's parts that took time,
    /// the longest first.
    fn into_stages(self) -> Map<String, Value> {
        let mut stages = self.stages;
        let used = serde_json::to_vec(&stages).map_or(0, |json| json.len());
        // Room is kept for the count of what did not fit.
        let mut left = MAX_STAGES_BYTES
            .saturating_sub(used)
            .saturating_sub(entry_bytes(DROPPED_STAGE, u64::from(u32::MAX)));
        let mut parts: Vec<((bool, String), u64)> = self
            .api_parts
            .into_iter()
            .filter(|(_, ms)| *ms > 0)
            .collect();
        parts.sort_by(|((side_a, name_a), ms_a), ((side_b, name_b), ms_b)| {
            side_a
                .cmp(side_b)
                .then(ms_b.cmp(ms_a))
                .then_with(|| name_a.cmp(name_b))
        });
        let mut dropped = 0_u64;
        for ((_, name), ms) in self.api_stages.into_iter().chain(parts) {
            let bytes = entry_bytes(&name, ms);
            if bytes <= left {
                left -= bytes;
                stages.insert(name, Value::from(ms));
            } else {
                dropped += 1;
            }
        }
        if dropped > 0 {
            stages.insert(DROPPED_STAGE.to_string(), Value::from(dropped));
        }
        stages
    }
}

/// Where the current task records: the call's collector, and the name of
/// the side task it runs in, if it is one ([`carry_stages`]).
#[derive(Clone)]
struct StageScope {
    collected: Arc<Mutex<Collected>>,
    side: Option<&'static str>,
}

impl StageScope {
    fn with<R>(&self, record: impl FnOnce(&mut Collected) -> R) -> R {
        // A poisoned lock still holds labels and numbers worth keeping.
        let mut collected = self
            .collected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        record(&mut collected)
    }
}

tokio::task_local! {
    static TASK_STAGES: StageScope;
}

/// Run `future`, collecting the stages recorded in its task and in the side
/// tasks it carried its stages into, up to the moment it finishes.
pub async fn run_collecting_stages<F>(future: F) -> (F::Output, Map<String, Value>)
where
    F: std::future::Future,
{
    let scope = StageScope {
        collected: Arc::new(Mutex::new(Collected::default())),
        side: None,
    };
    let output = TASK_STAGES.scope(scope.clone(), future).await;
    let stages = scope.with(std::mem::take).into_stages();
    (output, stages)
}

/// `future`, reporting the API requests it makes into the current call's
/// stages under `side` (`<side>_api_<request>_n`, `_ms`, `_body_ms` and the
/// API's own `_cs_<stage>_ms`), for work the call runs in a task of its own.
/// Call it in the call's task, before the future is spawned. Stages the work
/// records by name are not taken (they would overwrite the call's own), nor
/// are its cancelled attempts: a side task can be cut off after the call has
/// been answered, and what it records then reaches nobody.
pub fn carry_stages<F>(
    side: &'static str,
    future: F,
) -> impl std::future::Future<Output = F::Output>
where
    F: std::future::Future,
{
    let scope = TASK_STAGES
        .try_with(|scope| StageScope {
            collected: scope.collected.clone(),
            side: Some(side),
        })
        .ok();
    async move {
        match scope {
            Some(scope) => TASK_STAGES.scope(scope, future).await,
            None => future.await,
        }
    }
}

/// Whether the current task collects stages: a caller can skip measuring
/// what nobody will read.
pub fn collecting_stages() -> bool {
    TASK_STAGES.try_with(|_| ()).is_ok()
}

/// Record how long a stage took, in milliseconds.
pub fn record_stage_ms(name: &str, elapsed: std::time::Duration) {
    let ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
    record_stage(name, Value::from(ms));
}

/// Record a stage's value: a number, a bool, a short label, or a list of
/// short labels. Anything else, and anything past [`MAX_STAGES`], is dropped.
pub fn record_stage(name: &str, value: Value) {
    let Some(value) = bounded_value(value) else {
        return;
    };
    if name.is_empty() || name.len() > MAX_NAME_LEN || !name.bytes().all(is_label_byte) {
        return;
    }
    let _ = TASK_STAGES.try_with(|scope| {
        if scope.side.is_some() {
            return;
        }
        scope.with(|collected| {
            let stages = &mut collected.stages;
            if stages.len() < MAX_STAGES || stages.contains_key(name) {
                stages.insert(name.to_string(), value);
            }
        });
    });
}

fn is_label_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':' | b'.')
}

fn bounded_label(label: &str) -> Option<Value> {
    (!label.is_empty() && label.len() <= MAX_LABEL_LEN && label.bytes().all(is_label_byte))
        .then(|| Value::String(label.to_string()))
}

fn bounded_value(value: Value) -> Option<Value> {
    match value {
        Value::Number(_) | Value::Bool(_) => Some(value),
        Value::String(label) => bounded_label(&label),
        Value::Array(items) => Some(Value::Array(
            items
                .iter()
                .filter_map(|item| item.as_str().and_then(bounded_label))
                .take(MAX_LABELS)
                .collect(),
        )),
        _ => None,
    }
}

/// Add `delta` to a numeric stage of `stages`, starting it at zero, while
/// `stages` holds fewer than `most` or already has it.
fn add_to(stages: &mut Map<String, Value>, most: usize, name: String, delta: u64) {
    if let Some(current) = stages.get_mut(&name) {
        *current = Value::from(current.as_u64().unwrap_or(0).saturating_add(delta));
    } else if stages.len() < most {
        stages.insert(name, Value::from(delta));
    }
}

/// The stage label of an API request worth timing on its own: the search
/// endpoints, and the lookups a search makes around them. Other requests are
/// not timed one by one (the call's `api_calls` and `api_ms_sum` count them).
fn api_stage_key(api_path: &str) -> Option<&'static str> {
    let path = api_path.split('?').next().unwrap_or_default();
    let mut segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .skip_while(|segment| matches!(*segment, "api" | "v1"));
    match (segments.next(), segments.next()) {
        (Some("search"), Some(mode)) => match mode {
            "hybrid" => Some("api_hybrid"),
            "semantic" => Some("api_semantic"),
            "keyword" => Some("api_keyword"),
            "pattern" => Some("api_pattern"),
            "exhaustive" => Some("api_exhaustive"),
            "refactor" => Some("api_refactor"),
            "explore" => Some("api_explore"),
            "team" => Some("api_team"),
            "crawl" => Some("api_crawl"),
            "guided" => Some("api_guided"),
            _ => None,
        },
        (Some("graph"), Some("dependencies")) => Some("api_graph_dependencies"),
        (Some("graph"), Some("usages")) => Some("api_graph_usages"),
        (Some("projects"), Some(_)) if path.ends_with("/working-set") => Some("api_working_set"),
        (Some("integrations"), _) if path.ends_with("/vcs/search") => Some("api_vcs_search"),
        _ => None,
    }
}

/// The request an API attempt is recorded as: its label, with the side
/// task's name in front when it runs in one.
#[derive(Clone)]
struct ApiStageName {
    scope: StageScope,
    key: &'static str,
}

impl ApiStageName {
    fn current(api_path: &str) -> Option<Self> {
        let key = api_stage_key(api_path)?;
        let scope = TASK_STAGES.try_with(StageScope::clone).ok()?;
        Some(Self { scope, key })
    }

    fn stage(&self, suffix: &str) -> String {
        match self.scope.side {
            Some(side) => format!("{side}_{}_{suffix}", self.key),
            None => format!("{}_{suffix}", self.key),
        }
    }

    fn add(&self, suffix: &str, delta: u64) {
        let name = self.stage(suffix);
        self.scope
            .with(|collected| add_to(&mut collected.stages, MAX_STAGES, name, delta));
    }

    /// Add `ms` to what the API reported under `name` (`cs-retrieval`, or a
    /// stage's part such as `cs-ret-vector`) for this request.
    fn add_api_reported(&self, name: &str, ms: u64) {
        let is_part = name
            .strip_prefix("cs-")
            .is_some_and(|rest| rest.contains('-'));
        let key = (
            self.scope.side.is_some(),
            self.stage(&format!("{}_ms", name.replace('-', "_"))),
        );
        self.scope.with(|collected| {
            let (reported, most) = if is_part {
                (&mut collected.api_parts, MAX_API_PARTS)
            } else {
                (&mut collected.api_stages, MAX_API_STAGES)
            };
            if let Some(sum) = reported.get_mut(&key) {
                *sum = sum.saturating_add(ms);
            } else if reported.len() < most {
                reported.insert(key, ms);
            }
        });
    }
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// One API attempt, timed as a stage of the current call: on drop it adds to
/// `<label>_n` and `<label>_ms` when it got its answer, or to
/// `<label>_cancelled` and `<label>_cancelled_ms` when it was dropped first
/// (a caller's timeout cut it off), which is the time no API log shows.
pub struct ApiStage {
    name: Option<ApiStageName>,
    started: std::time::Instant,
    answered: bool,
}

/// Start timing an API attempt to `api_path`. Outside a collecting call, or
/// for a request not worth its own stage, this does nothing.
pub fn api_stage(api_path: &str) -> ApiStage {
    ApiStage {
        name: ApiStageName::current(api_path),
        started: std::time::Instant::now(),
        answered: false,
    }
}

impl ApiStage {
    /// The attempt got its answer (or failed with one).
    pub fn answered(mut self) {
        self.answered = true;
    }

    /// The attempt got its answer, whose `Server-Timing` header lines say
    /// where the API spent its time: each `cs-<name>;dur=<ms>` entry adds to
    /// `<label>_cs_<name>_ms`. Other entries, and everything in an entry but
    /// its name and duration, are ignored.
    pub fn answered_with_server_timing<'a>(
        mut self,
        header_lines: impl IntoIterator<Item = &'a str>,
    ) {
        self.answered = true;
        let Some(name) = &self.name else {
            return;
        };
        for line in header_lines {
            for (stage, ms) in server_timing_stages(line) {
                name.add_api_reported(stage, ms);
            }
        }
    }
}

impl Drop for ApiStage {
    fn drop(&mut self) {
        let Some(name) = &self.name else {
            return;
        };
        let ms = elapsed_ms(self.started);
        if self.answered {
            name.add("n", 1);
            name.add("ms", ms);
        } else if name.scope.side.is_none() {
            name.add("cancelled", 1);
            name.add("cancelled_ms", ms);
        }
    }
}

/// The body of one answered API attempt, timed from its response headers
/// until it is read and parsed.
pub struct ApiBodyStage {
    name: Option<ApiStageName>,
    started: std::time::Instant,
}

/// Start timing the body of an answer from `api_path`. Outside a collecting
/// call, or for a request not worth its own stage, this does nothing.
pub fn api_body_stage(api_path: &str) -> ApiBodyStage {
    ApiBodyStage {
        name: ApiStageName::current(api_path),
        started: std::time::Instant::now(),
    }
}

impl ApiBodyStage {
    /// The body was read and parsed: adds to `<label>_body_ms`.
    pub fn read(self) {
        if let Some(name) = &self.name {
            name.add("body_ms", elapsed_ms(self.started));
        }
    }
}

/// The API's own stages and parts in one `Server-Timing` header line, each
/// with its name and whole milliseconds. Only entries named `cs-` plus
/// lowercase letters, digits and dashes with a finite, non-negative `dur`
/// are taken: a description, or a name of any other shape, is never recorded.
fn server_timing_stages(line: &str) -> impl Iterator<Item = (&str, u64)> + '_ {
    line.split(',')
        .take(MAX_SERVER_TIMING_ENTRIES)
        .filter_map(|entry| {
            let mut parts = entry.split(';');
            let name = parts.next()?.trim();
            let rest = name.strip_prefix("cs-")?;
            if rest.is_empty()
                || name.len() > MAX_SERVER_STAGE_NAME_LEN
                || !rest
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            {
                return None;
            }
            let ms = parts.find_map(|param| {
                let (key, value) = param.split_once('=')?;
                key.trim()
                    .eq_ignore_ascii_case("dur")
                    .then(|| value.trim().trim_matches('"').parse::<f64>().ok())
                    .flatten()
            })?;
            if !ms.is_finite() || ms < 0.0 {
                return None;
            }
            Some((name, ms.min(MAX_SERVER_STAGE_MS).round() as u64))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn stages_recorded_in_the_call_come_back_with_its_output() {
        let (output, stages) = run_collecting_stages(async {
            assert!(collecting_stages());
            record_stage_ms("primary_ms", std::time::Duration::from_millis(412));
            record_stage("cache", json!("miss"));
            record_stage(
                "fallback_stages",
                json!(["requested:hybrid", "post_rank_fusion"]),
            );
            record_stage("related_found", json!(2));
            7
        })
        .await;
        assert_eq!(output, 7);
        assert_eq!(
            Value::Object(stages),
            json!({
                "primary_ms": 412,
                "cache": "miss",
                "fallback_stages": ["requested:hybrid", "post_rank_fusion"],
                "related_found": 2,
            })
        );
    }

    #[tokio::test]
    async fn nothing_the_caller_typed_can_be_recorded() {
        let (_, stages) = run_collecting_stages(async {
            record_stage("query", json!("how does auth work?"));
            record_stage("path", json!("src/secret file.rs"));
            record_stage("labels", json!(["ok", "has space", {"a": 1}]));
            record_stage("object", json!({"query": "x"}));
            record_stage("bad name!", json!(1));
        })
        .await;
        assert_eq!(Value::Object(stages), json!({"labels": ["ok"]}));
    }

    #[tokio::test]
    async fn one_call_keeps_at_most_max_stages() {
        let (_, stages) = run_collecting_stages(async {
            for n in 0..(MAX_STAGES + 10) {
                record_stage(&format!("stage_{n}"), json!(n));
            }
            record_stage("stage_0", json!("updated"));
        })
        .await;
        assert_eq!(stages.len(), MAX_STAGES);
        assert_eq!(stages["stage_0"], json!("updated"));
    }

    #[test]
    fn recording_outside_a_call_does_nothing() {
        assert!(!collecting_stages());
        record_stage("primary_ms", json!(1));
    }

    #[test]
    fn only_search_requests_and_their_lookups_get_a_stage() {
        assert_eq!(api_stage_key("/search/hybrid"), Some("api_hybrid"));
        assert_eq!(
            api_stage_key("/api/v1/search/exhaustive?x=1"),
            Some("api_exhaustive")
        );
        assert_eq!(
            api_stage_key("/projects/11111111-1111-4111-8111-111111111111/working-set"),
            Some("api_working_set")
        );
        assert_eq!(
            api_stage_key("/integrations/workspaces/abc/vcs/search?q=x"),
            Some("api_vcs_search")
        );
        assert_eq!(
            api_stage_key("/graph/dependencies"),
            Some("api_graph_dependencies")
        );
        assert_eq!(api_stage_key("/memory/search"), None);
        assert_eq!(api_stage_key("/projects/abc"), None);
        assert_eq!(api_stage_key("/search/unknown-mode"), None);
    }

    #[tokio::test]
    async fn answered_and_cancelled_api_attempts_add_up_separately() {
        let (_, stages) = run_collecting_stages(async {
            api_stage("/search/hybrid").answered();
            api_stage("/search/hybrid").answered();
            // A caller's timeout drops this one before its answer.
            let cut = api_stage("/search/semantic");
            drop(cut);
            api_stage("/memory/search").answered();
        })
        .await;
        assert_eq!(stages["api_hybrid_n"], json!(2));
        assert!(stages.contains_key("api_hybrid_ms"));
        assert_eq!(stages["api_semantic_cancelled"], json!(1));
        assert!(stages.contains_key("api_semantic_cancelled_ms"));
        assert!(!stages.contains_key("api_semantic_n"));
        assert_eq!(stages.len(), 4);
    }

    #[test]
    fn api_stages_cost_nothing_outside_a_call() {
        let stage = api_stage("/search/hybrid");
        assert!(stage.name.is_none());
        stage.answered_with_server_timing(["cs-api;dur=5"]);
        let body = api_body_stage("/search/hybrid");
        assert!(body.name.is_none());
        body.read();
    }

    #[tokio::test]
    async fn the_apis_own_stages_are_summed_per_request() {
        let (_, stages) = run_collecting_stages(async {
            api_stage("/search/hybrid").answered_with_server_timing([
                "cs-permit;dur=0, cs-access;dur=1, cs-retrieval;dur=216, cs-api;dur=284",
            ]);
            // A second hybrid request, its header split over two lines, with
            // a fraction, a description and no space after a comma.
            api_stage("/search/hybrid").answered_with_server_timing([
                "cs-retrieval;dur=100.4,cs-api;dur=120",
                "cs-post;desc=\"rerank\";dur=7",
            ]);
            api_stage("/search/semantic").answered_with_server_timing(["cs-api;dur=64"]);
            api_body_stage("/search/semantic").read();
        })
        .await;
        assert_eq!(stages["api_hybrid_n"], json!(2));
        assert_eq!(stages["api_hybrid_cs_permit_ms"], json!(0));
        assert_eq!(stages["api_hybrid_cs_access_ms"], json!(1));
        assert_eq!(stages["api_hybrid_cs_retrieval_ms"], json!(316));
        assert_eq!(stages["api_hybrid_cs_api_ms"], json!(404));
        assert_eq!(stages["api_hybrid_cs_post_ms"], json!(7));
        assert_eq!(stages["api_semantic_n"], json!(1));
        assert_eq!(stages["api_semantic_cs_api_ms"], json!(64));
        assert!(stages["api_semantic_body_ms"].is_u64());
        // Two requests' attempts and times, one body, six API stages.
        assert_eq!(stages.len(), 4 + 1 + 6, "{stages:?}");
    }

    #[tokio::test]
    async fn a_name_the_api_adds_later_is_recorded_as_it_is_named() {
        let (_, stages) = run_collecting_stages(async {
            api_stage("/search/keyword")
                .answered_with_server_timing(["cs-rerank-v2;dur=12, cs-queue;dur=340"]);
        })
        .await;
        assert_eq!(stages["api_keyword_cs_rerank_v2_ms"], json!(12));
        assert_eq!(stages["api_keyword_cs_queue_ms"], json!(340));
    }

    /// The API's stages follow one another and add up to its total; the
    /// parts of a stage can overlap, so each is kept under its own name and
    /// nothing is added up across names. A part that took no time is left
    /// out; a stage is kept even at zero, so its absence means it did not
    /// run.
    #[tokio::test]
    async fn a_stages_parts_are_kept_beside_it_and_never_added_to_it() {
        let (_, stages) = run_collecting_stages(async {
            api_stage("/search/hybrid").answered_with_server_timing([
                "cs-permit;dur=0, cs-retrieval;dur=200, cs-ret-vector;dur=150, \
                 cs-ret-bm25;dur=120, cs-ret-path;dur=0, cs-other;dur=0, cs-api;dur=210",
            ]);
        })
        .await;
        assert_eq!(stages["api_hybrid_cs_permit_ms"], json!(0));
        assert_eq!(stages["api_hybrid_cs_retrieval_ms"], json!(200));
        assert_eq!(stages["api_hybrid_cs_ret_vector_ms"], json!(150));
        assert_eq!(stages["api_hybrid_cs_ret_bm25_ms"], json!(120));
        assert_eq!(stages["api_hybrid_cs_other_ms"], json!(0));
        assert_eq!(stages["api_hybrid_cs_api_ms"], json!(210));
        assert!(!stages.contains_key("api_hybrid_cs_ret_path_ms"));
        assert!(!stages.contains_key(DROPPED_STAGE));
    }

    #[tokio::test]
    async fn only_cs_names_and_their_durations_are_taken_from_the_header() {
        let long_name = format!("cs-{};dur=1", "a".repeat(MAX_SERVER_STAGE_NAME_LEN));
        let (_, mut stages) = run_collecting_stages(async {
            api_stage("/search/keyword").answered_with_server_timing([
                "db;dur=5, cache;desc=\"how does auth work\";dur=2",
                "cs-;dur=1, cs-Upper;dur=1, cs-has space;dur=1, cs-how_does_auth_work;dur=3",
                "cs-described;desc=\"src/secret file.rs\", cs-no-number;dur=soon",
                "cs-negative;dur=-4, cs-nan;dur=NaN, cs-endless;dur=inf",
                long_name.as_str(),
                "cs-huge;dur=1e12;desc=\"how does auth work\"",
            ]);
            // A request with no stage of its own records no header either.
            api_stage("/memory/search").answered_with_server_timing(["cs-api;dur=9"]);
        })
        .await;
        assert!(stages.remove("api_keyword_ms").is_some());
        assert_eq!(
            Value::Object(stages),
            json!({
                "api_keyword_n": 1,
                "api_keyword_cs_huge_ms": 3_600_000,
            })
        );
    }

    /// The API refuses an event whose metadata is over its size limit, so
    /// a call with many requests keeps what matters most: everything the
    /// tool recorded, every stage of the API, and the longest parts.
    #[tokio::test]
    async fn a_calls_stages_stay_within_the_events_size_limit() {
        let requests = ["/search/hybrid", "/search/semantic", "/search/keyword"];
        let (_, stages) = run_collecting_stages(async {
            for n in 0..30 {
                record_stage(&format!("stage_{n}"), json!(n));
            }
            for request in requests {
                // Twelve stages and fifty parts, as long a header as is read.
                let stage_names = [
                    "permit",
                    "analysis",
                    "access",
                    "prepare",
                    "retrieval",
                    "post",
                    "literal",
                    "linked",
                    "signals",
                    "checkout",
                    "other",
                    "api",
                ];
                let stages_line = stage_names
                    .iter()
                    .map(|name| format!("cs-{name};dur=40"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let parts_line = (0..50)
                    .map(|part| format!("cs-ret-part-{part:02};dur={}", 100 + part))
                    .collect::<Vec<_>>()
                    .join(", ");
                api_stage(request)
                    .answered_with_server_timing([stages_line.as_str(), parts_line.as_str()]);
                let side = carry_stages("related", async move {
                    api_stage(request)
                        .answered_with_server_timing(["cs-api;dur=9, cs-ret-x;dur=999"]);
                });
                crate::spawn_with_task_context(side)
                    .await
                    .expect("the side task");
            }
        })
        .await;
        let bytes = serde_json::to_vec(&stages).unwrap().len();
        assert!(bytes <= MAX_STAGES_BYTES, "{bytes} bytes");
        assert!(bytes > MAX_STAGES_BYTES - 100, "the room is used: {bytes}");
        // Everything the tool recorded and every stage of the API is there.
        for n in 0..30 {
            assert!(stages.contains_key(&format!("stage_{n}")));
        }
        for request in ["hybrid", "semantic", "keyword"] {
            assert_eq!(stages[&format!("api_{request}_n")], json!(1));
            assert_eq!(stages[&format!("api_{request}_cs_permit_ms")], json!(40));
            assert_eq!(stages[&format!("api_{request}_cs_api_ms")], json!(40));
            assert_eq!(
                stages[&format!("related_api_{request}_cs_api_ms")],
                json!(9)
            );
            // Of the parts, the longest are kept first.
            assert_eq!(
                stages[&format!("api_{request}_cs_ret_part_49_ms")],
                json!(149)
            );
        }
        // The call's own parts come before a side task's, however long.
        assert!(!stages.contains_key("api_hybrid_cs_ret_part_00_ms"));
        assert!(!stages.contains_key("related_api_hybrid_cs_ret_x_ms"));
        let kept_parts = stages
            .keys()
            .filter(|name| name.contains("_cs_ret_"))
            .count();
        assert_eq!(
            stages[DROPPED_STAGE],
            json!(3 * 51 - kept_parts),
            "{kept_parts} parts kept"
        );
    }

    #[tokio::test]
    async fn only_the_first_entries_of_a_header_line_are_read() {
        let (_, stages) = run_collecting_stages(async {
            let line = (0..MAX_SERVER_TIMING_ENTRIES + 5)
                .map(|entry| format!("cs-e{entry};dur=1"))
                .collect::<Vec<_>>()
                .join(", ");
            api_stage("/search/keyword").answered_with_server_timing([line.as_str()]);
        })
        .await;
        let read = stages.keys().filter(|name| name.contains("_cs_")).count();
        assert_eq!(read, MAX_SERVER_TIMING_ENTRIES);
        assert!(stages.contains_key("api_keyword_cs_e0_ms"));
    }

    #[tokio::test]
    async fn a_side_task_reports_its_api_requests_into_the_call_under_its_name() {
        let (_, stages) = run_collecting_stages(async {
            let side = carry_stages("related", async {
                assert!(collecting_stages());
                // A stage recorded by name would overwrite the call's own.
                record_stage("cache", json!("hit"));
                api_stage("/search/keyword").answered_with_server_timing(["cs-api;dur=30"]);
                api_body_stage("/search/keyword").read();
                // Cut off before its answer: not counted in a side task.
                drop(api_stage("/search/keyword"));
            });
            crate::spawn_with_task_context(side)
                .await
                .expect("the side task");
            record_stage("cache", json!("miss"));
            api_stage("/search/keyword").answered_with_server_timing(["cs-api;dur=50"]);
        })
        .await;
        assert_eq!(stages["cache"], json!("miss"));
        assert_eq!(stages["api_keyword_n"], json!(1));
        assert_eq!(stages["api_keyword_cs_api_ms"], json!(50));
        assert_eq!(stages["related_api_keyword_n"], json!(1));
        assert_eq!(stages["related_api_keyword_cs_api_ms"], json!(30));
        assert!(stages["related_api_keyword_body_ms"].is_u64());
        assert!(!stages.contains_key("related_api_keyword_cancelled"));
        assert!(!stages.contains_key("api_keyword_cancelled"));
    }

    #[tokio::test]
    async fn a_task_that_did_not_carry_the_stages_records_nothing() {
        let (_, stages) = run_collecting_stages(async {
            crate::spawn_with_task_context(async {
                assert!(!collecting_stages());
                api_stage("/search/keyword").answered_with_server_timing(["cs-api;dur=30"]);
            })
            .await
            .expect("the detached task");
        })
        .await;
        assert!(stages.is_empty(), "{stages:?}");
    }

    #[tokio::test]
    async fn carrying_stages_outside_a_call_only_runs_the_work() {
        let output = carry_stages("related", async {
            assert!(!collecting_stages());
            api_stage("/search/keyword").answered();
            7
        })
        .await;
        assert_eq!(output, 7);
    }
}
