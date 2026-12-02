//! Where one tool call spent its time, stage by stage, for the call's
//! telemetry event.
//!
//! The HTTP transport runs each tool call inside [`run_collecting_stages`];
//! a tool records its stages with [`record_stage_ms`] and [`record_stage`],
//! and the transport puts what was recorded in the `tool_call` event's
//! metadata under `stages`. Outside a collecting scope (stdio, tests, a
//! detached task) recording does nothing.
//!
//! Only labels and numbers belong here: stage names are fixed in code, and a
//! value is a number, a bool, a short label or a list of short labels, never
//! a query, a path or anything the caller typed.

use serde_json::{Map, Value};

/// Most stages kept per call, so one event's metadata stays small.
pub const MAX_STAGES: usize = 40;
/// Longest stage name kept.
const MAX_NAME_LEN: usize = 48;
/// Longest label kept, and most labels in a list.
const MAX_LABEL_LEN: usize = 48;
const MAX_LABELS: usize = 12;

tokio::task_local! {
    static TASK_STAGES: std::cell::RefCell<Map<String, Value>>;
}

/// Run `future`, collecting the stages recorded in its task.
pub async fn run_collecting_stages<F>(future: F) -> (F::Output, Map<String, Value>)
where
    F: std::future::Future,
{
    TASK_STAGES
        .scope(std::cell::RefCell::new(Map::new()), async move {
            let output = future.await;
            let stages = TASK_STAGES.with(|stages| std::mem::take(&mut *stages.borrow_mut()));
            (output, stages)
        })
        .await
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
    let _ = TASK_STAGES.try_with(|stages| {
        let mut stages = stages.borrow_mut();
        if stages.len() < MAX_STAGES || stages.contains_key(name) {
            stages.insert(name.to_string(), value);
        }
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

/// Add `delta` to a numeric stage, starting it at zero.
fn add_to_stage(name: &str, delta: u64) {
    let _ = TASK_STAGES.try_with(|stages| {
        let mut stages = stages.borrow_mut();
        if let Some(current) = stages.get_mut(name) {
            *current = Value::from(current.as_u64().unwrap_or(0).saturating_add(delta));
        } else if stages.len() < MAX_STAGES {
            stages.insert(name.to_string(), Value::from(delta));
        }
    });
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

/// One API attempt, timed as a stage of the current call: on drop it adds to
/// `<label>_n` and `<label>_ms` when it got its answer, or to
/// `<label>_cancelled` and `<label>_cancelled_ms` when it was dropped first
/// (a caller's timeout cut it off), which is the time no API log shows.
pub struct ApiStage {
    key: Option<&'static str>,
    started: std::time::Instant,
    answered: bool,
}

/// Start timing an API attempt to `api_path`. Outside a collecting call, or
/// for a request not worth its own stage, this does nothing.
pub fn api_stage(api_path: &str) -> ApiStage {
    ApiStage {
        key: collecting_stages()
            .then(|| api_stage_key(api_path))
            .flatten(),
        started: std::time::Instant::now(),
        answered: false,
    }
}

impl ApiStage {
    /// The attempt got its answer (or failed with one).
    pub fn answered(mut self) {
        self.answered = true;
    }
}

impl Drop for ApiStage {
    fn drop(&mut self) {
        let Some(key) = self.key else {
            return;
        };
        let ms = self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        if self.answered {
            add_to_stage(&format!("{key}_n"), 1);
            add_to_stage(&format!("{key}_ms"), ms);
        } else {
            add_to_stage(&format!("{key}_cancelled"), 1);
            add_to_stage(&format!("{key}_cancelled_ms"), ms);
        }
    }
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
        assert!(stage.key.is_none());
        stage.answered();
    }
}
