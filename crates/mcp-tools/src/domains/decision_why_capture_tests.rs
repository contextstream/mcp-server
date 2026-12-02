//! What each capture tool sends and says for a decision: a capture never
//! loses a field its caller sent and never changes route on its own, a
//! rationale is only the one the caller gave, and a decision saved without
//! one says so.
//!
//! Also: every "read the rest" call an answer names is run against the
//! `memory` tool with the record the API returns for it, and must show the
//! rest.

use super::write_visibility_tests::{
    one_write, personal_mode_session, serve, text_of, Api, CREATED, PROJECT, WORKSPACE,
};
use crate::domains::excerpt::ReadWith;
use crate::domains::memory::MemoryTool;
use crate::domains::session::{SessionCaptureTool, SessionTool};
use crate::registry::ToolHandler;
use mcp_types::tool::ToolResult;
use serde_json::{json, Value};

const NODE: &str = "55555555-5555-4555-8555-555555555555";
const EVENTS: &str = "POST /api/v1/memory/events ";
const DECISIONS: &str = "POST /api/v1/memory/decisions ";

/// The decision of the report, in shape: what was built and where it is
/// checked, and no reason for choosing it.
const WHAT_ONLY: &str = "Added a per-branch linear-history rule. It is checked in the merge check (web, API, auto-merge, merge queue; force-merge cannot bypass it). Config is stored as JSON, so no database migration is needed.";
/// The same with a sentence that says "because".
const WHAT_WITH_BECAUSE: &str = "Force-merge cannot bypass the rule. I chose this because you said every way of merging must respect it. Config is stored as JSON.";
const RATIONALE: &str = "You said every way of merging must respect it.";
const NOTICE_START: &str = "[NO_RATIONALE] Saved with no rationale";

#[derive(Clone, Copy, Debug)]
enum Through {
    /// The standalone `session_capture` tool.
    CaptureTool,
    /// `session(action="capture")`.
    Session,
    /// `memory(action="create_decision")`.
    Memory,
}

fn decision(content: &str) -> Value {
    json!({"event_type": "decision", "title": "Linear history per branch",
           "content": content, "workspace_id": WORKSPACE, "project_id": PROJECT})
}

/// One capture: the tool's answer, its structured content, and every
/// request the API received.
struct Captured {
    text: String,
    structured: Value,
    requests: Vec<(String, Value)>,
}

impl Captured {
    /// The body of the one write on `route`.
    fn sent(&self, route: &str) -> Value {
        one_write(&self.requests, route)
    }

    fn wrote_to(&self, route: &str) -> bool {
        self.requests
            .iter()
            .any(|(line, _)| !line.starts_with("GET ") && line.contains(route))
    }
}

async fn capture(through: Through, mut call: Value, api: Api) -> Captured {
    let (client, session, listener) = personal_mode_session().await;
    let server = serve(listener, api);
    let result: ToolResult = match through {
        Through::CaptureTool => SessionCaptureTool::new(client, session).execute(call).await,
        Through::Session => {
            call["action"] = json!("capture");
            SessionTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                .execute(call)
                .await
        }
        Through::Memory => {
            call["action"] = json!("create_decision");
            call.as_object_mut().expect("object").remove("event_type");
            MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer())
                .execute(call)
                .await
        }
    }
    .expect("the capture succeeds");
    Captured {
        text: text_of(&result),
        structured: result.structured_content.clone().unwrap_or(Value::Null),
        requests: server.await.expect("server"),
    }
}

fn tags(body: &Value) -> Vec<String> {
    body.get("tags")
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_decision_with_no_rationale_is_saved_as_it_is_and_the_answer_says_so() {
    for through in [Through::CaptureTool, Through::Session] {
        let captured = capture(through, decision(WHAT_ONLY), Api::default()).await;
        let body = captured.sent(EVENTS);
        // Saved, with its own text and nothing added to it or to its tags.
        assert_eq!(body["content"], WHAT_ONLY, "{body}");
        assert!(tags(&body).is_empty(), "{body}");
        assert!(body["metadata"].get("decision").is_none(), "{body}");
        let text = &captured.text;
        assert!(
            text.contains("Captured: Linear history per branch"),
            "{text}"
        );
        assert!(text.contains(NOTICE_START), "{text}");
        assert!(text.contains("never make one up."), "{text}");
        // The notice names no call: none adds a rationale afterwards.
        assert!(!text.contains("update_node"), "{text}");
        assert_eq!(
            captured.structured["rationale_status"], "not_recorded",
            "{through:?}"
        );
    }
}

#[tokio::test]
async fn a_capture_never_changes_route_or_shape_because_of_what_its_text_says() {
    // A sentence with "because" in the content sent the capture to the typed
    // route, with another answer, no scope recovery and no conflict warning.
    for content in [WHAT_ONLY, WHAT_WITH_BECAUSE] {
        let captured = capture(Through::CaptureTool, decision(content), Api::default()).await;
        assert!(captured.wrote_to(EVENTS), "{content}");
        assert!(!captured.wrote_to("/memory/decisions"), "{content}");
        let body = captured.sent(EVENTS);
        assert_eq!(body["content"], content);
        // Nothing is read out of the text as its rationale.
        assert!(body["metadata"].get("decision").is_none(), "{body}");
        let structured = &captured.structured;
        assert_eq!(structured["id"], CREATED, "{structured}");
        assert_eq!(
            structured["operation_status"]["operation"], "session_capture",
            "{structured}"
        );
        assert!(
            structured.get("user_visibility_hint").is_some(),
            "{structured}"
        );
        assert!(
            captured
                .text
                .contains("Captured: Linear history per branch (ID: "),
            "{}",
            captured.text
        );
        assert_eq!(structured["rationale_status"], "not_recorded");
    }
}

#[tokio::test]
async fn a_rationale_given_to_session_capture_rides_on_the_event_with_every_other_field() {
    // The standalone tool took no rationale before. Given one, it must not
    // drop the provenance, code references and importance beside it.
    let mut call = decision(WHAT_ONLY);
    call["rationale"] = json!(RATIONALE);
    call["alternatives"] =
        json!(["a server-side hook", {"option": "a CI check", "rejected_reason": "skippable"}]);
    call["provenance"] = json!({"repo": "example/repo", "branch": "main"});
    call["code_refs"] = json!([{"file_path": "src/merge.rs"}]);
    call["importance"] = json!("critical");
    call["tags"] = json!(["merge"]);
    let captured = capture(Through::CaptureTool, call, Api::default()).await;
    assert!(!captured.wrote_to("/memory/decisions"));
    let body = captured.sent(EVENTS);
    assert_eq!(body["content"], WHAT_ONLY, "{body}");
    assert_eq!(
        body["metadata"]["decision"],
        json!({
            "rationale": RATIONALE,
            "alternatives": [
                {"option": "a server-side hook"},
                {"option": "a CI check", "rejected_reason": "skippable"}
            ]
        }),
        "{body}"
    );
    assert_eq!(
        body["provenance"],
        json!({"repo": "example/repo", "branch": "main"})
    );
    assert_eq!(body["code_refs"], json!([{"file_path": "src/merge.rs"}]));
    assert_eq!(body["metadata"]["importance"], "critical", "{body}");
    assert_eq!(tags(&body), vec!["merge".to_string()]);
    assert!(!captured.text.contains("NO_RATIONALE"), "{}", captured.text);
    assert!(!captured.text.contains("NOT_SAVED"), "{}", captured.text);
    assert_eq!(captured.structured["rationale_status"], "given");
}

#[tokio::test]
async fn session_capture_takes_alternatives_as_a_string_as_the_other_capture_tools_do() {
    let mut call = decision(WHAT_ONLY);
    call["alternatives"] = json!("[\"MySQL\", \"SQLite\"]");
    let captured = capture(Through::CaptureTool, call, Api::default()).await;
    assert_eq!(
        captured.sent(EVENTS)["metadata"]["decision"]["alternatives"],
        json!([{"option": "MySQL"}, {"option": "SQLite"}])
    );
}

#[tokio::test]
async fn a_capture_with_no_content_is_accepted_as_it_was() {
    // A reason in the title, or alternatives, sent an empty content to the
    // typed route, which refused it.
    let mut titled = decision("");
    titled["title"] = json!("Use Postgres because the team runs it");
    let mut blank = decision("   ");
    blank["alternatives"] = json!(["MySQL"]);
    for call in [titled, blank] {
        let captured = capture(Through::CaptureTool, call.clone(), Api::default()).await;
        assert!(captured.wrote_to(EVENTS), "{call}");
        assert!(captured.text.contains("Captured: "), "{}", captured.text);
    }
}

#[tokio::test]
async fn session_capture_keeps_a_typed_decision_typed_and_an_event_only_field_on_the_event() {
    // As before: rationale and nothing the typed route lacks -> typed.
    let mut typed = decision(WHAT_ONLY);
    typed["rationale"] = json!(RATIONALE);
    typed["category"] = json!("merge");
    let captured = capture(
        Through::Session,
        typed.clone(),
        Api {
            stored: json!({"node_id": NODE}),
            ..Api::default()
        },
    )
    .await;
    let body = captured.sent(DECISIONS);
    assert_eq!(body["rationale"], RATIONALE, "{body}");
    assert_eq!(body["category"], "merge", "{body}");
    assert_eq!(captured.structured["rationale_status"], "given");
    assert!(!captured.text.contains("NOT_SAVED"), "{}", captured.text);

    // The typed route has no provenance, code_refs or importance: with one
    // of them the capture stays an event, which carries them and the
    // decision's fields. They were dropped without a word.
    for (field, value) in [
        ("provenance", json!({"repo": "example/repo"})),
        ("code_refs", json!([{"file_path": "src/merge.rs"}])),
        ("importance", json!("high")),
    ] {
        let mut call = decision(WHAT_ONLY);
        call["rationale"] = json!(RATIONALE);
        call["scope"] = json!("repository");
        call["confidence"] = json!(0.5);
        call[field] = value.clone();
        let captured = capture(Through::Session, call, Api::default()).await;
        assert!(!captured.wrote_to("/memory/decisions"), "{field}");
        let body = captured.sent(EVENTS);
        assert_eq!(
            body["metadata"]["decision"],
            json!({"rationale": RATIONALE, "scope": "repository", "confidence": 0.5}),
            "{field}: {body}"
        );
        let kept = match field {
            "importance" => &body["metadata"]["importance"],
            other => &body[other],
        };
        assert_eq!(kept, &value, "{field}: {body}");
        assert_eq!(captured.structured["rationale_status"], "given", "{field}");
    }
}

#[tokio::test]
async fn a_field_a_capture_cannot_keep_is_named_in_its_answer() {
    // A decision as an event has no category and cannot name the decision
    // it replaces: both were dropped silently.
    let mut plain = decision(WHAT_WITH_BECAUSE);
    plain["category"] = json!("database");
    plain["supersedes"] = json!(NODE);
    let captured = capture(Through::Session, plain, Api::default()).await;
    assert!(captured.wrote_to(EVENTS));
    assert!(
        captured.text.contains(
            "[NOT_SAVED] category, supersedes: these belong to a typed decision; give rationale"
        ),
        "{}",
        captured.text
    );
    assert_eq!(
        captured.structured["not_saved"],
        json!(["category", "supersedes"])
    );

    let mut both = decision(WHAT_ONLY);
    both["rationale"] = json!(RATIONALE);
    both["importance"] = json!("high");
    both["category"] = json!("database");
    let captured = capture(Through::Session, both, Api::default()).await;
    assert!(
        captured
            .text
            .contains("[NOT_SAVED] category: a decision saved with provenance, code_refs or importance is saved as an event"),
        "{}",
        captured.text
    );

    // A rationale on something that is not a decision has no place either.
    let mut note = json!({"event_type": "note", "title": "Note", "content": "Body",
                          "workspace_id": WORKSPACE, "project_id": PROJECT});
    note["rationale"] = json!(RATIONALE);
    let captured = capture(Through::CaptureTool, note, Api::default()).await;
    let body = captured.sent(EVENTS);
    assert!(body["metadata"].get("decision").is_none(), "{body}");
    assert!(
        captured
            .text
            .contains("[NOT_SAVED] rationale, alternatives, scope, confidence: these are kept for a decision only"),
        "{}",
        captured.text
    );
    assert!(captured.structured.get("rationale_status").is_none());
}

#[tokio::test]
async fn a_typed_decision_with_no_rationale_says_so_and_sends_only_what_it_was_given() {
    for content in [WHAT_ONLY, WHAT_WITH_BECAUSE] {
        let captured = capture(
            Through::Memory,
            decision(content),
            Api {
                stored: json!({"node_id": NODE}),
                ..Api::default()
            },
        )
        .await;
        let body = captured.sent(DECISIONS);
        assert!(body.get("rationale").is_none(), "{body}");
        assert!(body.get("alternatives").is_none(), "{body}");
        assert!(tags(&body).is_empty(), "{body}");
        assert!(captured.text.contains(NOTICE_START), "{}", captured.text);
        assert_eq!(captured.structured["rationale_status"], "not_recorded");
    }
}

#[tokio::test]
async fn an_answer_does_not_say_a_rationale_was_saved_when_the_api_returned_an_older_decision() {
    // The API answers a title it already holds with that decision and
    // `deduplicated: true`. The answer said the new rationale was stored.
    let mut call = decision(WHAT_ONLY);
    call["rationale"] = json!(RATIONALE);
    let captured = capture(
        Through::Memory,
        call,
        Api {
            stored: json!({"node_id": NODE, "deduplicated": true}),
            ..Api::default()
        },
    )
    .await;
    let text = &captured.text;
    assert!(
        text.contains("deduplicated against an existing decision"),
        "{text}"
    );
    assert!(
        text.contains("[DEDUPLICATED] The API returned a decision it already holds under this title. Do not take this call's content or rationale as saved"),
        "{text}"
    );
    assert!(!text.contains("NO_RATIONALE"), "{text}");
    assert_eq!(
        captured.structured["rationale_status"],
        "existing_decision_returned"
    );
}

#[tokio::test]
async fn an_api_without_the_typed_route_keeps_a_given_rationale_in_the_content() {
    let mut call = decision(WHAT_ONLY);
    call["rationale"] = json!("Asked for by the owner.");
    let captured = capture(
        Through::Memory,
        call,
        Api {
            missing: Some("/memory/decisions"),
            ..Api::default()
        },
    )
    .await;
    let body = captured.sent(EVENTS);
    assert_eq!(
        body["content"],
        format!("{WHAT_ONLY}\n\n### Rationale\nAsked for by the owner."),
        "{body}"
    );
    assert_eq!(
        body["provenance"]["structured"]["rationale"], "Asked for by the owner.",
        "{body}"
    );
    assert!(
        captured
            .text
            .contains("[PARTIAL] typed decision endpoint unavailable"),
        "{}",
        captured.text
    );
    assert_eq!(captured.structured["rationale_status"], "given");
}

#[tokio::test]
async fn a_capture_that_is_not_a_decision_is_untouched() {
    let call = json!({"event_type": "note", "title": "Note", "content": WHAT_WITH_BECAUSE,
                      "workspace_id": WORKSPACE, "project_id": PROJECT});
    let captured = capture(Through::CaptureTool, call, Api::default()).await;
    let body = captured.sent(EVENTS);
    assert!(tags(&body).is_empty(), "{body}");
    assert!(!captured.text.contains("NO_RATIONALE"), "{}", captured.text);
    assert!(!captured.text.contains("NOT_SAVED"), "{}", captured.text);
    assert!(captured.structured.get("rationale_status").is_none());
}

#[test]
fn session_capture_asks_for_the_rationale_in_its_schema() {
    let (client, session) = {
        let config = crate::testing::TestFixtures::test_config();
        let client = mcp_client::ContextStreamClient::new(config.clone());
        let session = std::sync::Arc::new(mcp_session::SessionManager::new(client.clone(), config));
        (client, session)
    };
    let schema = SessionCaptureTool::new(client, session).input_schema();
    let rationale = &schema["properties"]["rationale"];
    assert_eq!(rationale["type"], "string", "{schema}");
    assert!(
        rationale["description"]
            .as_str()
            .unwrap()
            .contains("never invent one"),
        "{rationale}"
    );
    assert_eq!(schema["properties"]["alternatives"]["type"], "array");
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    assert!(!required.contains(&json!("rationale")), "{required:?}");
}

// ---------------------------------------------------------------------------
// The calls an answer names to read the rest
// ---------------------------------------------------------------------------

/// Runs the call `reader` names against the `memory` tool, with `record` as
/// what the API returns for it; returns the answer and the request line.
async fn read_with(reader: ReadWith<'_>, record: Value) -> (String, String) {
    let (action, argument) = reader.action().expect("the reader names an action");
    let id = reader.id().expect("the reader has an id");
    // What the marker prints is exactly this call.
    assert_eq!(
        reader.call().unwrap(),
        format!("memory(action=\"{action}\", {argument}=\"{id}\")")
    );
    let (client, session, listener) = personal_mode_session().await;
    let server = serve(
        listener,
        Api {
            stored: record,
            ..Api::default()
        },
    );
    let mut call = json!({"action": action, "workspace_id": WORKSPACE});
    call[argument] = json!(id);
    let result = MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer())
        .execute(call)
        .await
        .unwrap_or_else(|error| panic!("{action} {id}: {error}"));
    let requests = server.await.expect("server");
    let line = requests
        .iter()
        .map(|(line, _)| line.clone())
        .find(|line| line.starts_with("GET ") && line.contains(id))
        .unwrap_or_else(|| panic!("no read of {id}: {requests:?}"));
    (text_of(&result), line)
}

fn long_text() -> String {
    (1..=60)
        .map(|n| format!("Sentence {n:03} says a little more in here."))
        .collect::<Vec<_>>()
        .join(" ")
}

#[tokio::test]
async fn the_call_named_for_a_decision_node_shows_its_whole_text_and_its_rationale() {
    // The record as `GET /memory/nodes/:id` returns a decision: its
    // rationale is in `context.decision`.
    let row = json!({"id": NODE, "source": "node"});
    let (text, line) = read_with(
        ReadWith::for_decision(&row),
        json!({"id": NODE, "node_type": "decision", "summary": "Linear history per branch",
               "details": long_text(),
               "context": {"decision": {"rationale": RATIONALE,
                                        "alternatives": [{"option": "a CI check"}]}}}),
    )
    .await;
    assert!(line.contains(&format!("/memory/nodes/{NODE}")), "{line}");
    assert!(text.contains(&long_text()), "{text}");
    assert!(
        text.contains(&format!(
            "\n\nRationale:\n{RATIONALE}\n\nAlternatives considered:\n- a CI check"
        )),
        "{text}"
    );
}

#[tokio::test]
async fn the_call_named_for_a_decision_that_is_still_an_event_shows_its_rationale() {
    // The decisions list sends a reader to get_event for `source: "event"`.
    // get_event printed the content and neither the rationale nor that
    // there was none. The record as `GET /memory/events/:id` returns it:
    // the rationale is in `metadata.decision`.
    let row = json!({"id": NODE, "source": "event"});
    let reader = ReadWith::for_decision(&row);
    assert_eq!(reader, ReadWith::Event(NODE));
    let (text, line) = read_with(
        reader,
        json!({"id": NODE, "event_type": "decision", "title": "Linear history per branch",
               "content": long_text(),
               "metadata": {"original_type": "decision",
                            "decision": {"rationale": RATIONALE}}}),
    )
    .await;
    assert!(line.contains(&format!("/memory/events/{NODE}")), "{line}");
    assert!(text.contains(&long_text()), "{text}");
    assert!(
        text.contains(&format!("\n\nRationale:\n{RATIONALE}")),
        "{text}"
    );

    // One saved without a rationale says so.
    let (text, _) = read_with(
        reader,
        json!({"id": NODE, "event_type": "decision", "title": "Linear history per branch",
               "content": "Checked on every merge path.", "metadata": {}}),
    )
    .await;
    assert!(
        text.contains(
            "Checked on every merge path.\n\nrationale: none recorded (this decision was saved without one)"
        ),
        "{text}"
    );
    // A note is not a decision: nothing is said about a rationale.
    let (text, _) = read_with(
        reader,
        json!({"id": NODE, "event_type": "note", "title": "Note", "content": "Body of the note.",
               "metadata": {}}),
    )
    .await;
    assert!(text.contains("Body of the note."), "{text}");
    assert!(!text.contains("rationale"), "{text}");
}

#[tokio::test]
async fn the_call_named_for_a_lesson_shows_the_whole_lesson() {
    // A lesson as `GET /memory/events/:id` returns it (recorded from the
    // API, 2026-12-02): an event of type lesson whose content holds
    // trigger, impact and prevention in full.
    let prevention = long_text();
    let (text, line) = read_with(
        ReadWith::Event(NODE),
        json!({"id": NODE, "event_type": "lesson", "title": "Quote paths with spaces",
               "content": format!("Trigger: A path with a space broke the command.\nImpact: The build failed.\nPrevention: {prevention}"),
               "metadata": {"original_type": "lesson", "prevention": prevention,
                            "severity": "high"}}),
    )
    .await;
    assert!(line.contains(&format!("/memory/events/{NODE}")), "{line}");
    assert!(
        text.contains(&format!("Prevention: {prevention}")),
        "{text}"
    );
    assert!(!text.contains("rationale"), "{text}");
}

#[tokio::test]
async fn the_call_named_for_a_doc_and_for_a_transcript_reads_that_record() {
    let row = json!({"id": NODE, "title": "Runbook", "doc_type": "runbook"});
    let (text, line) = read_with(
        ReadWith::for_item(&row),
        json!({"id": NODE, "title": "Runbook", "doc_type": "runbook", "content": long_text()}),
    )
    .await;
    assert!(line.contains(&format!("/docs/{NODE}")), "{line}");
    assert!(text.contains(&long_text()), "{text}");

    let row = json!({"id": "row-7", "transcript_id": NODE});
    let (_, line) = read_with(
        ReadWith::for_item(&row),
        json!({"id": NODE, "title": "Session", "messages": [
            {"role": "user", "content": "Why linear history?"}]}),
    )
    .await;
    assert!(line.contains(&format!("/transcripts/{NODE}")), "{line}");
}

#[test]
fn a_row_without_a_usable_id_names_no_call() {
    // "row-1" passed to get_transcript is refused as not a UUID, and to
    // get_node it is looked up as a title.
    for row in [
        json!({"id": "row-1", "result_type": "event"}),
        json!({"id": "Linear history", "source": "event"}),
        json!({"title": "No id at all"}),
    ] {
        assert_eq!(ReadWith::for_item(&row).call(), None, "{row}");
        assert_eq!(ReadWith::for_decision(&row).call(), None, "{row}");
    }
}
