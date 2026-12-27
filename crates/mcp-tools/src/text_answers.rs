//! Which answers a coding agent gets as their text alone.
//!
//! A tool answers with a text and, over HTTP, with a structured part that
//! holds the same records as fields. Claude Code, VS Code and Codex hand the
//! model the structured part whenever there is one and drop the text. For a
//! memory search or an inbox that part was tens of thousands of tokens of
//! ids, dates and repeated bodies, often more than the client shows at all,
//! while the text beside it said the same in a few hundred lines.
//!
//! So a call from a coding agent's client ([`WireResponseContext::model_reads_text`])
//! is answered in one of three ways:
//!
//! - A call listed in [`TEXT_SAYS_EVERYTHING`] is answered with its text, as
//!   the local server has always answered every call.
//! - Any other answer whose fields are larger than a client shows
//!   ([`MOST_FIELD_BYTES`]) goes out as its text too when the text has
//!   something to say, with a line that says so ([`fields_left_out_note`]).
//! - Everything else goes out with both parts.
//!
//! Programs, chat gateways and clients nobody knows get both parts, always.
//!
//! The rule is applied where a call ends (`ToolRegistry::execute`), not where
//! a result is written out: `search` and `context` measure their own budgets
//! with that writer, and must measure what is really sent.
//!
//! It concerns answers over HTTP that are no errors. The local server sends an
//! answer's fields for a few tools only. Two of them are about a command's run,
//! `check` and `verify`: their answer is what the command printed, which stands
//! in the text alone. They ask for the text themselves, and also for a check
//! that failed ([`for_a_model`]).

use mcp_types::tool::{ContentItem, ToolResult};
use serde_json::Value;

use crate::wire_tokens::WireResponseContext;

/// The calls whose text says everything a reader can act on: what was found
/// or done, the ids to go on with, what is missing or was cut, and the call
/// that returns the rest. By tool family; the read-only twins and the tools
/// for one action count as their family ([`Call::of`]).
///
/// Put a call here only after comparing its text with its fields. `search`
/// and `context` decide for themselves, and `init` is short already.
const TEXT_SAYS_EVERYTHING: &[(&str, &[&str])] = &[
    (
        "memory",
        &[
            "search",
            "decisions",
            "create_decision",
            "create_node",
            "get_node",
            "update_node",
            "delete_node",
            "supersede_node",
            "list_nodes",
            "create_event",
            "get_event",
            "update_event",
            "delete_event",
            "list_events",
            "import_batch",
            "create_task",
            "get_task",
            "update_task",
            "delete_task",
            "list_tasks",
            "create_todo",
            "get_todo",
            "update_todo",
            "complete_todo",
            "delete_todo",
            "list_todos",
            "create_diagram",
            "get_diagram",
            "update_diagram",
            "delete_diagram",
            "list_diagrams",
            "create_doc",
            "get_doc",
            "update_doc",
            "delete_doc",
            "list_docs",
            "create_roadmap",
            "list_transcripts",
            "get_transcript",
            "search_transcripts",
            "team_tasks",
            "team_todos",
            "team_diagrams",
            "team_docs",
        ],
    ),
    (
        "session",
        &[
            "capture",
            "capture_lesson",
            "update_lesson",
            "supersede_lesson",
            "get_lessons",
            "remember",
            "recall",
            "smart_search",
            "delta",
            "user_context",
            "resume_list",
            "capture_plan",
            "get_plan",
            "update_plan",
            "list_plans",
        ],
    ),
    ("entity", &["list", "get", "create", "update"]),
    (
        "coordination",
        &[
            "agents",
            "queue",
            "inbox",
            "list",
            "get",
            "check_in",
            "register",
            "set_title",
            "share",
            "send",
            "reply",
            "read",
            "ack",
            "dismiss",
            "route_preview",
            "settings",
        ],
    ),
];

/// The most bytes of fields a coding agent is sent: about 10,000 tokens, where
/// Claude Code warns and Codex cuts (Claude Code refuses at 25,000).
const MOST_FIELD_BYTES: usize = 40_000;

/// A text of fewer characters may be only a heading ("Found 40 files."): its
/// fields then go out whatever their size, and the client keeps them in a file.
const TEXT_WITH_SUBSTANCE_CHARS: usize = 1_000;

/// One call, by its tool family and what it was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Call {
    tool: String,
    family: String,
    action: String,
}

impl Call {
    /// `memory_read(action="search")`, `memory(action="search")` and the
    /// catalog's `memory_search` are all `memory`, `search`.
    pub(crate) fn of(tool: &str, input: &Value) -> Self {
        let asked = input
            .get("action")
            .and_then(Value::as_str)
            .map(|action| action.trim().to_ascii_lowercase());
        let (family, action) = match (tool, asked) {
            ("memory_read", Some(action)) => ("memory", action),
            ("session_read", Some(action)) => ("session", action),
            ("capture_plan", _) => ("session", "capture_plan".to_string()),
            (name, Some(action)) => (name, action),
            (name, None) => ["memory", "session"]
                .into_iter()
                .find_map(|family| {
                    let action = name.strip_prefix(family)?.strip_prefix('_')?;
                    Some((family, action.to_string()))
                })
                .unwrap_or((name, String::new())),
        };
        Self {
            tool: tool.to_string(),
            family: family.to_string(),
            action,
        }
    }

    fn text_says_everything(&self) -> bool {
        TEXT_SAYS_EVERYTHING
            .iter()
            .any(|(family, actions)| *family == self.family && actions.contains(&&*self.action))
    }

    /// These hold to a budget of their own over the whole answer.
    fn keeps_its_own_budget(&self) -> bool {
        matches!(self.family.as_str(), "search" | "context" | "init")
    }
}

/// `result` as the reader behind `wire` gets it: marked to go out as its text
/// alone ([`ToolResult::mark_text_is_the_answer`]), or as it is.
pub(crate) fn for_its_reader(
    call: &Call,
    result: ToolResult,
    wire: &WireResponseContext,
) -> ToolResult {
    if !wire.model_reads_text
        || !wire.include_structured
        || result.is_error
        || result.text_is_the_answer()
    {
        return result;
    }
    let Some(fields) = result.structured_content.as_ref() else {
        return result;
    };
    let text_chars: usize = result.content.iter().map(text_chars_of).sum();
    if call.text_says_everything() {
        return if text_chars > 0 {
            result.mark_text_is_the_answer()
        } else {
            result
        };
    }
    if call.keeps_its_own_budget() || text_chars < TEXT_WITH_SUBSTANCE_CHARS {
        return result;
    }
    let field_bytes = serde_json::to_string(fields).map_or(0, |fields| fields.len());
    if field_bytes <= MOST_FIELD_BYTES {
        return result;
    }
    let mut result = result.mark_text_is_the_answer();
    if let Some(ContentItem::Text { text }) = result.content.first_mut() {
        crate::domains::scope_line::append_before_scope_line(
            text,
            &fields_left_out_note(&call.tool, field_bytes),
        );
    }
    result
}

/// `result`, whose text says all of it, a failure's too: for a coding agent's client marked to
/// go out as that text alone, on every transport. A program gets both parts.
pub(crate) fn for_a_model(result: ToolResult) -> ToolResult {
    if crate::client_identity::model_reads_tool_text() {
        result.mark_text_is_the_answer()
    } else {
        result
    }
}

fn text_chars_of(item: &ContentItem) -> usize {
    match item {
        ContentItem::Text { text } => text.trim().chars().count(),
        _ => 0,
    }
}

/// What an answer says when its fields were left out for their size.
fn fields_left_out_note(tool: &str, field_bytes: usize) -> String {
    format!(
        "\n\n[ANSWER_SIZE] This is the text of the answer. Its fields ({} KB) are more than a client shows and were left out. For more than the text says, ask {tool} for fewer rows, a narrower filter or one record by its id.",
        field_bytes.div_ceil(1_000)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_identity::run_with_client_name;
    use crate::wire_tokens::tool_result_payload;
    use serde_json::json;

    fn wire_of(client: Option<&str>) -> WireResponseContext {
        futures_now(run_with_client_name(client.map(str::to_string), async {
            WireResponseContext::http_jsonrpc(Some(json!(1)), None, None)
        }))
    }

    /// A future that never waits.
    fn futures_now<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    fn answered(
        tool: &str,
        input: Value,
        text: &str,
        fields: Value,
        client: Option<&str>,
    ) -> Value {
        let wire = wire_of(client);
        let result = for_its_reader(
            &Call::of(tool, &input),
            ToolResult::with_structured(text, fields),
            &wire,
        );
        tool_result_payload(&result, &wire)
    }

    #[test]
    fn one_call_has_one_name_whichever_tool_it_goes_through() {
        let search = Call::of("memory", &json!({"action": "search"}));
        assert_eq!((&*search.family, &*search.action), ("memory", "search"));
        for (tool, input) in [
            ("memory_read", json!({"action": "search"})),
            ("memory_read", json!({"action": " Search "})),
            ("memory_search", json!({"query": "x"})),
        ] {
            let call = Call::of(tool, &input);
            assert_eq!(
                (&*call.family, &*call.action),
                ("memory", "search"),
                "{tool}"
            );
        }
        for (tool, input, family, action) in [
            ("memory_update_doc", json!({}), "memory", "update_doc"),
            (
                "session_capture",
                json!({"title": "x"}),
                "session",
                "capture",
            ),
            (
                "session_read",
                json!({"action": "recall"}),
                "session",
                "recall",
            ),
            (
                "capture_plan",
                json!({"title": "x"}),
                "session",
                "capture_plan",
            ),
            (
                "entity",
                json!({"kind": "ticket", "action": "get"}),
                "entity",
                "get",
            ),
            ("search", json!({"query": "x"}), "search", ""),
        ] {
            let call = Call::of(tool, &input);
            assert_eq!((&*call.family, &*call.action), (family, action), "{tool}");
        }
    }

    #[test]
    fn a_coding_agent_gets_the_text_and_a_program_gets_both() {
        let fields = json!({"results": [{"id": "a", "title": "Keep it"}]});
        let ask = |client| {
            answered(
                "memory_read",
                json!({"action": "search", "query": "x"}),
                "1. Keep it (id: a)",
                fields.clone(),
                client,
            )
        };
        for agent in [
            "claude-code",
            "codex-mcp-client",
            "Visual Studio Code",
            "contextcode",
        ] {
            let sent = ask(Some(agent));
            assert_eq!(sent["content"][0]["text"], "1. Keep it (id: a)", "{agent}");
            assert_eq!(sent.get("structuredContent"), None, "{agent}");
            // The process's own mark is not sent.
            assert_eq!(sent.get("_meta"), None, "{agent}");
        }
        for reader in [
            Some("coflow-flo"),
            Some("chatgpt"),
            Some("somebody-new"),
            None,
        ] {
            assert_eq!(ask(reader)["structuredContent"], fields, "{reader:?}");
        }
    }

    #[test]
    fn a_call_that_is_not_listed_keeps_its_fields_until_they_are_too_large() {
        let small = json!({"files": ["a.rs"]});
        let large = json!({"files": vec!["crates/one/src/a_long_name_of_a_file.rs"; 2_000]});
        let words = "crates/one/src/a.rs\n".repeat(100);
        let ask = |text: &str, fields: &Value, client| {
            answered(
                "graph",
                json!({"action": "impact"}),
                text,
                fields.clone(),
                client,
            )
        };
        let agent = Some("claude-code");
        assert_eq!(ask(&words, &small, agent)["structuredContent"], small);
        // A heading alone is not an answer: the fields go out, whatever their size.
        assert_eq!(
            ask("Found 2000 files.", &large, agent)["structuredContent"],
            large
        );
        assert_eq!(ask(&words, &large, None)["structuredContent"], large);
        let cut = ask(&words, &large, agent);
        assert_eq!(cut.get("structuredContent"), None);
        let text = cut["content"][0]["text"].as_str().expect("text");
        assert!(text.starts_with("crates/one/src/a.rs\n"), "{text}");
        assert!(
            text.contains("[ANSWER_SIZE]") && text.contains("ask graph for fewer rows"),
            "{text}"
        );
    }

    #[test]
    fn errors_and_answers_with_their_own_budget_are_left_as_they_are() {
        let wire = wire_of(Some("claude-code"));
        let large = json!({"rows": vec!["a row of a large answer"; 4_000]});
        let words = "a row of a large answer\n".repeat(100);
        for tool in ["search", "context", "init"] {
            let result = for_its_reader(
                &Call::of(tool, &json!({"query": "x"})),
                ToolResult::with_structured(words.clone(), large.clone()),
                &wire,
            );
            assert!(!result.text_is_the_answer(), "{tool}");
        }
        let mut refused = ToolResult::with_structured("[ERROR] no", json!({"code": "x"}));
        refused.is_error = true;
        let refused = for_its_reader(
            &Call::of("memory", &json!({"action": "search"})),
            refused,
            &wire,
        );
        assert!(!refused.text_is_the_answer());
        // Nothing to read: the fields are all there is.
        let silent = for_its_reader(
            &Call::of("memory", &json!({"action": "search"})),
            ToolResult::with_structured("  \n", json!({"results": []})),
            &wire,
        );
        assert!(!silent.text_is_the_answer());
    }

    /// The listed families, registered as a server registers them.
    fn registered_families() -> crate::registry::ToolRegistry {
        use crate::domains;
        use std::sync::Arc;
        let config = crate::testing::TestFixtures::consolidated_config();
        let client = mcp_client::ContextStreamClient::new(config.clone());
        let session = Arc::new(mcp_session::SessionManager::new(
            client.clone(),
            config.clone(),
        ));
        let mut registry = crate::registry::ToolRegistry::new(&config);
        let index_keeper = Arc::new(domains::index_keeper::IndexKeeper::new(
            client.clone(),
            session.clone(),
            mcp_types::atlas_layer::noop_layer(),
            mcp_types::acceleration_layer::noop_acceleration_layer(),
        ));
        domains::session::register_session_tools(
            &mut registry,
            client.clone(),
            session.clone(),
            index_keeper,
        );
        domains::memory::register_memory_tools(&mut registry, client.clone(), session.clone());
        domains::entity::register_entity_tools(&mut registry, client.clone(), session.clone());
        domains::coordination::register_coordination_tools(&mut registry, client, session);
        registry
    }

    #[test]
    fn every_listed_call_exists() {
        let registry = registered_families();
        for (family, actions) in TEXT_SAYS_EVERYTHING {
            let tool = registry.get(family).unwrap_or_else(|| panic!("{family}"));
            let advertised: Vec<&str> = tool.input_schema["properties"]["action"]["enum"]
                .as_array()
                .unwrap_or_else(|| panic!("{family} lists its actions"))
                .iter()
                .filter_map(Value::as_str)
                .collect();
            for action in *actions {
                // What destroys moved to `delete` and is not advertised here.
                assert!(
                    advertised.contains(action) || action.starts_with("delete_"),
                    "{family} has no action {action}"
                );
            }
        }
    }
}
