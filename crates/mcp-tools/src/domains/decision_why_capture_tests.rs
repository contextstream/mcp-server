//! A decision is saved with its why, or saved as it is and marked as having
//! none: what each capture tool sends and says.

use super::write_visibility_tests::{
    one_write, personal_mode_session, serve, text_of, Api, CREATED, PROJECT, WORKSPACE,
};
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
const WHAT_AND_WHY: &str = "Force-merge cannot bypass the rule. I chose this because you said every way of merging must respect it. Config is stored as JSON.";
const STATED_WHY: &str = "I chose this because you said every way of merging must respect it.";

#[derive(Clone, Copy)]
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

/// Runs one capture; returns the tool's answer, its structured content and
/// the body of the one write on `route`.
async fn capture(
    through: Through,
    mut call: Value,
    route: &str,
    api: Api,
) -> (String, Value, Value) {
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
    let body = one_write(&server.await.expect("server"), route);
    (
        text_of(&result),
        result.structured_content.clone().unwrap_or(Value::Null),
        body,
    )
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
async fn a_decision_with_no_why_is_saved_as_it_is_tagged_and_the_answer_says_so() {
    for through in [Through::CaptureTool, Through::Session] {
        let (text, structured, body) =
            capture(through, decision(WHAT_ONLY), EVENTS, Api::default()).await;
        // Saved, with its own text and nothing added to it.
        assert_eq!(body["content"], WHAT_ONLY, "{body}");
        assert!(body.get("rationale").is_none(), "{body}");
        assert_eq!(tags(&body), vec!["no-rationale".to_string()], "{body}");
        assert!(
            text.contains("Captured: Linear history per branch"),
            "{text}"
        );
        assert!(
            text.contains("[NO_RATIONALE] Saved without a why: no rationale was given and the content states no reason"),
            "{text}"
        );
        assert!(
            text.contains("memory(action=\"decisions\", query=\"Linear history per branch\") to get its id, then memory(action=\"update_node\", node_id=\"<id>\", content=\"<its text, then: Why: the reason>\")"),
            "{text}"
        );
        assert!(text.ends_with("Do not make one up."), "{text}");
        assert_eq!(
            structured["rationale_status"], "not_recorded",
            "{structured}"
        );
    }
}

#[tokio::test]
async fn the_tag_is_added_to_the_callers_tags_once() {
    let mut call = decision(WHAT_ONLY);
    call["tags"] = json!(["merge", "No-Rationale"]);
    let (_, _, body) = capture(Through::CaptureTool, call, EVENTS, Api::default()).await;
    assert_eq!(
        tags(&body),
        vec!["merge".to_string(), "No-Rationale".to_string()]
    );
    let mut call = decision(WHAT_ONLY);
    call["tags"] = json!(["merge"]);
    let (_, _, body) = capture(Through::CaptureTool, call, EVENTS, Api::default()).await;
    assert_eq!(
        tags(&body),
        vec!["merge".to_string(), "no-rationale".to_string()]
    );
}

#[tokio::test]
async fn a_rationale_given_to_session_capture_is_saved_as_the_decisions_rationale() {
    // The standalone tool took no rationale before: the agent's why had no
    // field to go in.
    let mut call = decision(WHAT_ONLY);
    call["rationale"] = json!("You said every way of merging must respect it.");
    call["alternatives"] =
        json!(["a server-side hook", {"option": "a CI check", "rejected_reason": "skippable"}]);
    for through in [Through::CaptureTool, Through::Session] {
        let (text, structured, body) = capture(
            through,
            call.clone(),
            DECISIONS,
            Api {
                stored: json!({"node_id": NODE}),
                ..Api::default()
            },
        )
        .await;
        assert_eq!(
            body["rationale"], "You said every way of merging must respect it.",
            "{body}"
        );
        assert_eq!(
            body["alternatives"],
            json!([{"option": "a server-side hook"}, {"option": "a CI check", "rejected_reason": "skippable"}]),
            "{body}"
        );
        assert_eq!(body["content"], WHAT_ONLY, "{body}");
        assert!(tags(&body).is_empty(), "{body}");
        assert!(
            text.contains("Decision recorded: Linear history per branch"),
            "{text}"
        );
        assert!(!text.contains("NO_RATIONALE"), "{text}");
        assert!(!text.contains("Rationale ("), "{text}");
        assert_eq!(structured["rationale_status"], "given", "{structured}");
    }
}

#[tokio::test]
async fn a_reason_the_content_states_becomes_the_rationale_in_its_own_words() {
    for through in [Through::CaptureTool, Through::Session, Through::Memory] {
        let (text, structured, body) = capture(
            through,
            decision(WHAT_AND_WHY),
            DECISIONS,
            Api {
                stored: json!({"node_id": NODE}),
                ..Api::default()
            },
        )
        .await;
        assert_eq!(body["rationale"], STATED_WHY, "{body}");
        assert_eq!(body["content"], WHAT_AND_WHY, "{body}");
        assert!(tags(&body).is_empty(), "{body}");
        assert!(
            text.contains(&format!(
                "Rationale (the reason the content states): {STATED_WHY}"
            )),
            "{text}"
        );
        assert!(!text.contains("NO_RATIONALE"), "{text}");
        assert_eq!(
            structured["rationale_status"], "from_content",
            "{structured}"
        );
    }
}

#[tokio::test]
async fn a_capture_with_fields_the_typed_route_does_not_take_stays_an_event() {
    // provenance, code_refs and importance exist only on the events route:
    // a reason the content states stays in the content, and nothing the
    // caller sent is dropped.
    for (field, value) in [
        (
            "provenance",
            json!({"repo": "example/repo", "branch": "main"}),
        ),
        ("code_refs", json!([{"file_path": "src/merge.rs"}])),
        ("importance", json!("high")),
    ] {
        let mut call = decision(WHAT_AND_WHY);
        call[field] = value;
        let (text, structured, body) =
            capture(Through::CaptureTool, call, EVENTS, Api::default()).await;
        assert_eq!(body["content"], WHAT_AND_WHY, "{field}: {body}");
        assert!(tags(&body).is_empty(), "{field}: {body}");
        assert!(!text.contains("NO_RATIONALE"), "{field}: {text}");
        assert_eq!(structured["rationale_status"], "in_content", "{field}");
    }
}

#[tokio::test]
async fn a_typed_decision_with_no_why_is_marked_and_names_its_node() {
    let (text, structured, body) = capture(
        Through::Memory,
        decision(WHAT_ONLY),
        DECISIONS,
        Api {
            stored: json!({"node_id": NODE}),
            ..Api::default()
        },
    )
    .await;
    assert!(body.get("rationale").is_none(), "{body}");
    assert_eq!(tags(&body), vec!["no-rationale".to_string()], "{body}");
    assert!(
        text.contains(&format!(
            "save it now with memory(action=\"update_node\", node_id=\"{NODE}\", content=\"<its text, then: Why: the reason>\")"
        )),
        "{text}"
    );
    assert_eq!(
        structured["rationale_status"], "not_recorded",
        "{structured}"
    );
    assert_eq!(structured["id"], CREATED, "{structured}");
}

#[tokio::test]
async fn an_api_without_the_typed_route_keeps_a_derived_reason_out_of_the_content_twice() {
    let (text, structured, body) = capture(
        Through::CaptureTool,
        decision(WHAT_AND_WHY),
        EVENTS,
        Api {
            missing: Some("/memory/decisions"),
            ..Api::default()
        },
    )
    .await;
    // The content already holds the sentence: it is not appended under a
    // "Rationale" heading as a given one is.
    assert_eq!(body["content"], WHAT_AND_WHY, "{body}");
    assert_eq!(
        body["provenance"]["structured"]["rationale"], STATED_WHY,
        "{body}"
    );
    assert!(
        text.contains("[PARTIAL] typed decision endpoint unavailable"),
        "{text}"
    );
    assert_eq!(
        structured["rationale_status"], "from_content",
        "{structured}"
    );

    let mut call = decision(WHAT_ONLY);
    call["rationale"] = json!("Asked for by the owner.");
    let (_, _, body) = capture(
        Through::CaptureTool,
        call,
        EVENTS,
        Api {
            missing: Some("/memory/decisions"),
            ..Api::default()
        },
    )
    .await;
    assert_eq!(
        body["content"],
        format!("{WHAT_ONLY}\n\n### Rationale\nAsked for by the owner."),
        "{body}"
    );
}

#[tokio::test]
async fn a_capture_that_is_not_a_decision_is_untouched() {
    let call = json!({"event_type": "note", "title": "Note", "content": WHAT_ONLY,
                      "workspace_id": WORKSPACE, "project_id": PROJECT});
    let (text, structured, body) =
        capture(Through::CaptureTool, call, EVENTS, Api::default()).await;
    assert!(tags(&body).is_empty(), "{body}");
    assert!(!text.contains("NO_RATIONALE"), "{text}");
    assert!(structured.get("rationale_status").is_none(), "{structured}");
}

#[test]
fn session_capture_asks_for_the_why_in_its_schema() {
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
