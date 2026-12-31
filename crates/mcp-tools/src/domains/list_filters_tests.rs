//! Each list of the memory tool applies the filters it is given or refuses
//! them (ticket 39fc3063), against an API that filters as the real one does:
//! for docs, diagrams and tasks `is_personal=false` leaves nothing out, and
//! for nodes there is no filter but the type.

use super::super::memory::{MemoryInput, MemoryTool};
use super::*;
use crate::registry::ToolHandler;
use crate::testing::TestFixtures;
use mcp_client::ContextStreamClient;
use mcp_session::SessionManager;
use mcp_types::tool::{ContentItem, ToolResult};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const WORKSPACE: &str = "11111111-2222-4333-8444-555555555555";

/// One record as every list gives it. A node says in its context that it is private.
fn row(n: usize, personal: bool) -> Value {
    let day = n % 28 + 1;
    json!({
        "id": Uuid::from_u128(n as u128 + 1).to_string(),
        "title": format!("{} {n:04}", if personal { "Private" } else { "Team" }),
        "summary": format!("{} {n:04}", if personal { "Private" } else { "Team" }),
        "doc_type": "general",
        "diagram_type": "flowchart",
        "node_type": "decision",
        "event_type": "decision",
        "status": if n.is_multiple_of(2) { "pending" } else { "completed" },
        "created_at": format!("2026-12-{day:02}T10:00:00Z"),
        "updated_at": format!("2026-12-{day:02}T10:00:00Z"),
        "is_personal": personal,
    })
}

fn node(n: usize, personal: bool) -> Value {
    let mut node = row(n, personal);
    node.as_object_mut().unwrap().remove("is_personal");
    node["context"] = json!({ "is_personal": personal });
    node
}

fn param(path: &str, name: &str) -> Option<String> {
    path.split_once('?')?.1.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| urlencoding::decode(value).unwrap().into_owned())
    })
}

/// The API's answer to one list request.
fn answer(path: &str, rows: &[Value]) -> Value {
    let route = path.split('?').next().unwrap_or_default();
    let number = |name: &str| param(path, name).and_then(|value| value.parse::<usize>().ok());
    let own = match param(path, "scope").as_deref() {
        Some("team") => Some("false".to_string()),
        Some("personal") => Some("true".to_string()),
        Some(_) => None,
        None => param(path, "is_personal"),
    };
    let is_events = route.contains("/memory/events/");
    let listed: Vec<Value> = rows
        .iter()
        .filter(|row| {
            let personal = row["is_personal"] == true;
            let visible = match own.as_deref() {
                _ if route.contains("/memory/nodes/") => true,
                Some("true") => personal,
                Some("false") if is_events || route.ends_with("/todos") => !personal,
                _ => true,
            };
            let at = row["created_at"].as_str().unwrap();
            let within = !is_events
                || (param(path, "from").is_none_or(|from| at >= from.as_str())
                    && param(path, "to").is_none_or(|to| at <= to.as_str()));
            let status = param(path, "status").is_none_or(|status| row["status"] == status);
            // It compares what is stored.
            let priority = param(path, "priority").is_none_or(|asked| row["priority"] == asked);
            visible && within && status && priority
        })
        .cloned()
        .map(|mut row| {
            if row["priority"].is_null() {
                row["priority"] = json!("medium");
            }
            row
        })
        .collect();
    let size = number("per_page")
        .or(number("limit"))
        .unwrap_or(20)
        .clamp(1, 100);
    let start = number("offset").unwrap_or_else(|| (number("page").unwrap_or(1) - 1) * size);
    let total = listed.len();
    let mut page: Vec<Value> = listed.into_iter().skip(start).take(size).collect();
    // A doc whose source the reader can't open is taken out of the cut page.
    page.retain(|row| row["withheld"] != true);
    if route.ends_with("/tasks") && param(path, "include_total").is_none() {
        return json!(page);
    }
    json!({"items": page, "total": total, "per_page": size, "total_pages": total.div_ceil(size)})
}

/// A record as memory search gives it: its metadata says whose it is.
fn hit(row: &Value) -> Value {
    let mut metadata = json!({"title": row["title"]});
    if let Some(personal) = row.get("is_personal") {
        metadata["is_personal"] = personal.clone();
        metadata["workspace_id"] = json!(WORKSPACE);
    }
    // As the API marks a hit when it could not read in time whose it is.
    if row["owner_unread"] == true {
        metadata["is_personal"] = json!(true);
        metadata["workspace_id"] = Value::Null;
    }
    json!({"id": row["id"], "result_type": "KnowledgeNode", "score": 0.9, "metadata": metadata})
}

/// The JSON a request carries, of which `raw` has been read.
async fn body_of(socket: &mut tokio::net::TcpStream, mut raw: Vec<u8>) -> Value {
    let head = raw.windows(4).position(|end| end == b"\r\n\r\n").unwrap() + 4;
    let mut buffer = [0u8; 8192];
    loop {
        if let Ok(body) = serde_json::from_slice(&raw[head..]) {
            return body;
        }
        match socket.read(&mut buffer).await {
            Ok(read) if read > 0 => raw.extend_from_slice(&buffer[..read]),
            _ => panic!("no whole body"),
        }
    }
}

async fn send(socket: &mut tokio::net::TcpStream, data: Value) {
    let body = json!({"success": true, "data": data}).to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
}

/// The memory tool in a session on WORKSPACE, and the paths it asks an API that holds `rows`.
async fn tool(rows: Vec<Value>) -> (MemoryTool, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = TestFixtures::test_config();
    config.api_url = format!("http://{}", listener.local_addr().unwrap());
    config.default_project_id = None;
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (paths, rows) = (asked.clone(), Arc::new(rows));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (paths, rows) = (paths.clone(), rows.clone());
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buffer = [0u8; 8192];
                while !raw.windows(4).any(|end| end == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => raw.extend_from_slice(&buffer[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&raw).to_string();
                let path = request.split(' ').nth(1).unwrap_or_default().to_string();
                if path.ends_with("/memory/search") {
                    let asked = body_of(&mut socket, raw).await;
                    paths.lock().unwrap().push(asked.to_string());
                    let from = asked["offset"].as_u64().unwrap_or(0) as usize;
                    let size = asked["limit"].as_u64().unwrap_or(20) as usize;
                    let page: Vec<Value> = rows.iter().skip(from).take(size).map(hit).collect();
                    let next = (from + size < rows.len()).then_some(from + size);
                    let data = json!({"results": page, "next_offset": next, "more_may_exist": next.is_some(),
                                      "content_results": [{"title": "Private talk"}], "degraded": false});
                    return send(&mut socket, data).await;
                }
                let lists = ["/docs", "/tasks", "/todos", "/diagrams"]
                    .iter()
                    .any(|end| {
                        path.split('?')
                            .next()
                            .is_some_and(|route| route.ends_with(end))
                    })
                    || path.contains("/workspace/");
                let data = if lists {
                    paths.lock().unwrap().push(path.clone());
                    answer(&path, &rows)
                } else {
                    json!({})
                };
                send(&mut socket, data).await;
            });
        }
    });
    let client = ContextStreamClient::new(config.clone());
    let session = Arc::new(SessionManager::new(client.clone(), config));
    session
        .initialize(Some(WORKSPACE.parse().unwrap()), None, None, None)
        .await;
    let tool = MemoryTool::new(client, session, mcp_types::atlas_layer::noop_layer());
    asked.lock().unwrap().clear();
    (tool, asked)
}

fn call(action: &str, more: Value) -> Value {
    let mut call = json!({"action": action, "workspace_id": WORKSPACE});
    for (key, value) in more.as_object().unwrap() {
        call[key] = value.clone();
    }
    call
}

fn text(result: &ToolResult) -> String {
    match &result.content[0] {
        ContentItem::Text { text } => text.clone(),
        other => panic!("expected text, got {other:?}"),
    }
}

fn titles(result: &ToolResult) -> Vec<String> {
    let answer = result.structured_content.as_ref().expect("structured");
    let rows = ["items", "matches"]
        .iter()
        .find_map(|key| answer[*key].as_array())
        .or(answer.as_array())
        .unwrap_or_else(|| panic!("no rows: {answer}"));
    rows.iter()
        .map(|row| row["title"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn each_list_gives_only_the_private_or_only_the_team_items_asked_for() {
    for action in [
        "list_events",
        "list_docs",
        "list_nodes",
        "list_tasks",
        "list_todos",
        "list_diagrams",
    ] {
        let make = if action == "list_nodes" { node } else { row };
        let rows: Vec<Value> = (0..12).map(|n| make(n, n % 3 == 0)).collect();
        let mut asks = vec![json!({})];
        if action == "list_events" {
            asks.push(json!({"event_type": "decision"}));
        }
        if action == "list_docs" {
            asks.push(json!({"query": "Private Team"}));
        }
        for ask in asks {
            for (stated, private, team) in [(None, 4, 8), (Some(true), 4, 0), (Some(false), 0, 8)] {
                let (tool, _) = tool(rows.clone()).await;
                let mut ask = call(action, ask.clone());
                ask["limit"] = json!(50);
                if let Some(stated) = stated {
                    ask["is_personal"] = json!(stated);
                }
                let got = titles(&tool.execute(ask.clone()).await.expect("a list"));
                let of = |word: &str| got.iter().filter(|title| title.starts_with(word)).count();
                assert_eq!(
                    (of("Private"), of("Team")),
                    (private, team),
                    "{ask}: {got:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_team_list_holds_no_private_item_of_its_caller() {
    for action in ["team_docs", "team_tasks", "team_todos", "team_diagrams"] {
        let (tool, _) = tool((0..12).map(|n| row(n, n % 3 == 0)).collect()).await;
        for more in [json!({}), json!({"is_personal": false})] {
            let result = tool.execute(call(action, more)).await.expect("a list");
            let got = titles(&result);
            assert_eq!(got.len(), 8, "{action}: {got:?}");
            assert!(got.iter().all(|title| title.starts_with("Team")), "{got:?}");
        }
        let refused = tool.execute(call(action, json!({"is_personal": true})));
        let refused = refused.await.expect_err("private items").to_string();
        let own = action.replace("team_", "list_");
        assert!(refused.contains(&own), "{refused}");
    }
}

#[tokio::test]
async fn the_pages_of_a_picked_list_hold_each_item_once() {
    for action in ["list_docs", "list_nodes", "list_tasks", "list_diagrams"] {
        let make = if action == "list_nodes" { node } else { row };
        // The first page of the API holds private rows alone.
        let rows: Vec<Value> = (0..175).map(|n| make(n, n < 105 || n % 5 == 0)).collect();
        let wanted: Vec<String> = (0..175)
            .filter(|n| !(*n < 105 || n % 5 == 0))
            .map(|n| format!("Team {n:04}"))
            .collect();
        let (tool, _) = tool(rows).await;
        let (mut got, mut offset) = (Vec::new(), 0);
        for _ in 0..10 {
            let ask = json!({"is_personal": false, "limit": 25, "offset": offset});
            let page = tool.execute(call(action, ask)).await.expect("a page");
            got.extend(titles(&page));
            let answer = page.structured_content.as_ref().unwrap();
            assert!(answer.get("looked_through").is_none(), "{answer}");
            match answer["next_offset"].as_u64() {
                Some(next) => {
                    let more = format!("Pass offset={next} for more.");
                    assert!(text(&page).contains(&more), "{}", text(&page));
                    offset = next;
                }
                None => {
                    assert_eq!(answer["total"], wanted.len(), "{action}");
                    break;
                }
            }
        }
        assert_eq!(got, wanted, "{action}");
    }
}

#[tokio::test]
async fn a_list_that_was_not_read_to_its_end_says_so() {
    for action in ["list_docs", "team_docs", "list_nodes", "list_tasks"] {
        let make = if action == "list_nodes" { node } else { row };
        let (tool, asked) = tool((0..1_500).map(|n| make(n, true)).collect()).await;
        let ask = call(action, json!({"is_personal": false}));
        let shown = text(&tool.execute(ask).await.expect("a list"));
        assert!(shown.contains("were looked through"), "{action}: {shown}");
        // At most the small page and ten of the largest. The tasks come
        // without a count, so one row more is asked for.
        let asked = asked.lock().unwrap().len();
        let most = if action == "list_tasks" { 12 } else { 11 };
        assert!((10..=most).contains(&asked), "{action}: {asked}");
    }
}

/// Ten full pages looked like a part of a longer list, whatever came after.
#[tokio::test]
async fn a_list_of_just_the_rows_looked_through_is_whole() {
    for action in ["list_docs", "team_docs", "list_nodes", "list_tasks"] {
        let make = if action == "list_nodes" { node } else { row };
        for (rows, whole) in [(999, true), (1_000, true), (1_001, false)] {
            let (tool, _) = tool((0..rows).map(|n| make(n, n > 0)).collect()).await;
            let ask = call(action, json!({"is_personal": false}));
            let listed = tool.execute(ask).await.expect("a list");
            assert_eq!(titles(&listed), ["Team 0000"], "{action} {rows}");
            let said = text(&listed);
            assert_eq!(
                !said.contains("may be more"),
                whole,
                "{action} {rows}: {said}"
            );
        }
    }
}

/// The API may have taken the one row further out of its page.
#[tokio::test]
async fn a_withheld_doc_after_the_rows_looked_through_does_not_end_the_list() {
    let mut rows: Vec<Value> = (0..1_005).map(|n| row(n, true)).collect();
    rows[1_000]["withheld"] = json!(true);
    let (tool, _) = tool(rows).await;
    let ask = call("list_docs", json!({"is_personal": false}));
    let said = text(&tool.execute(ask).await.expect("a list"));
    assert!(said.contains("may be more"), "{said}");
}

#[tokio::test]
async fn nodes_and_events_are_listed_for_a_span_of_time() {
    for action in ["list_nodes", "list_events"] {
        let make = if action == "list_nodes" { node } else { row };
        let (tool, asked) = tool((0..28).map(|n| make(n, n % 2 == 0)).collect()).await;
        for (after, before, expected) in [
            (json!("2026-12-10"), json!("2026-12-12"), 3),
            (json!("2026-12-10T10:00:01Z"), json!("2026-12-12"), 2),
            (json!("2026-12-27T12:00:00+02:00"), Value::Null, 2),
            (Value::Null, json!("2026-12-01"), 1),
        ] {
            let ask = json!({"created_after": after, "created_before": before});
            let got = titles(&tool.execute(call(action, ask.clone())).await.unwrap());
            assert_eq!(got.len(), expected, "{action} {ask}: {got:?}");
        }
        asked.lock().unwrap().clear();
        let ask = call(action, json!({"created_after": "last week"}));
        let refused = tool.execute(ask).await.expect_err("no time").to_string();
        assert!(refused.contains("created_after \"last week\""), "{refused}");
        assert!(asked.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn status_is_taken_for_the_status_of_a_todo_or_task() {
    for (action, own) in [
        ("list_todos", "todo_status"),
        ("team_todos", "todo_status"),
        ("list_tasks", "task_status"),
        ("team_tasks", "task_status"),
    ] {
        let (tool, asked) = tool((0..10).map(|n| row(n, false)).collect()).await;
        for (ask, expected) in [
            (json!({"status": "completed"}), 5),
            (json!({"status": " Pending "}), 5),
            (json!({"status": "completed", own: "completed"}), 5),
            (json!({"status": "all"}), 10),
            (json!({"status": ""}), 10),
        ] {
            let got = titles(&tool.execute(call(action, ask.clone())).await.unwrap());
            assert_eq!(got.len(), expected, "{action} {ask}: {got:?}");
        }
        asked.lock().unwrap().clear();
        for ask in [
            json!({"status": "active"}),
            json!({"status": "pending", own: "completed"}),
        ] {
            let refused = tool.execute(call(action, ask)).await;
            let refused = refused.expect_err("refused").to_string();
            assert!(refused.contains(own), "{refused}");
        }
        assert!(asked.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_todo_scope_and_is_personal_must_agree() {
    let (tool, _) = tool((0..10).map(|n| row(n, n < 3)).collect()).await;
    let ask = json!({"scope": "all", "is_personal": true});
    let own = tool.execute(call("list_todos", ask)).await.unwrap();
    assert_eq!(titles(&own).len(), 3);
    for (action, ask) in [
        ("list_todos", json!({"scope": "team", "is_personal": true})),
        ("team_todos", json!({"scope": "personal"})),
    ] {
        let refused = tool.execute(call(action, ask)).await.expect_err("refused");
        assert!(refused.to_string().contains("contradicts"), "{refused}");
    }
}

/// Every filter of the tool on every list: it is applied, or the call is
/// refused with its name before anything is read.
#[tokio::test]
async fn a_filter_a_list_lacks_is_refused_by_name() {
    let (tool, asked) = tool(Vec::new()).await;
    let filters = [
        ("query", json!("dunning past-due")),
        ("node_type", json!("fact")),
        ("event_type", json!("bug")),
        ("doc_type", json!("spec")),
        ("diagram_type", json!("er")),
        ("status", json!("superseded")),
        ("task_status", json!("pending")),
        ("todo_status", json!("pending")),
        ("priority", json!("high")),
        ("todo_priority", json!("high")),
        ("plan_id", json!(WORKSPACE)),
        ("plan_step_id", json!("1")),
        ("scope", json!("team")),
        ("category", json!("billing")),
        ("since", json!("2026-12-01T00:00:00Z")),
        ("source", json!("chat")),
        ("created_after", json!("2026-12-01T00:00:00Z")),
        ("created_before", json!("2026-12-01T00:00:00Z")),
        ("updated_after", json!("2026-12-01T00:00:00Z")),
        ("updated_before", json!("2026-12-01T00:00:00Z")),
        ("due_after", json!("2026-12-01T00:00:00Z")),
        ("due_before", json!("2026-12-01T00:00:00Z")),
        ("completed_after", json!("2026-12-01T00:00:00Z")),
        ("completed_before", json!("2026-12-01T00:00:00Z")),
        ("started_after", json!("2026-12-01T00:00:00Z")),
        ("started_before", json!("2026-12-01T00:00:00Z")),
        ("is_personal", json!(false)),
    ];
    let mut refusals = 0;
    for action in [
        "list_nodes",
        "list_events",
        "list_tasks",
        "list_todos",
        "list_diagrams",
        "list_docs",
        "list_transcripts",
        "team_tasks",
        "team_todos",
        "team_diagrams",
        "team_docs",
        "team_discussions",
        "team_transcript_topics",
        "decisions",
    ] {
        let applied = applied_by(action).expect("a list");
        for (name, value) in &filters {
            let mut input: MemoryInput =
                serde_json::from_value(call(action, json!({*name: value}))).unwrap();
            let checked = check(action, &mut input);
            if applied.contains(name) {
                assert!(checked.is_ok(), "{action} {name}: {checked:?}");
                continue;
            }
            let ask = call(action, json!({*name: value}));
            let refused = tool.execute(ask).await.expect_err("refused").to_string();
            assert!(refused.contains(action), "{refused}");
            assert!(refused.contains(name), "{action} {name}: {refused}");
            refusals += 1;
            // Left blank, as some clients send what they do not use, it asks for nothing.
            if value.is_string() {
                let mut input: MemoryInput =
                    serde_json::from_value(call(action, json!({*name: " "}))).unwrap();
                assert!(check(action, &mut input).is_ok(), "{action} {name}");
            }
        }
    }
    assert!(refusals > 200, "{refusals}");
    assert!(asked.lock().unwrap().is_empty());
}

#[test]
fn other_actions_and_a_type_that_says_the_same_are_left_alone() {
    for ask in [
        json!({"action": "search", "query": "x", "status": "active"}),
        json!({"action": "update_todo", "status": "active", "is_personal": true}),
        json!({"action": "decisions", "event_type": "decision", "node_type": "Decision"}),
        json!({"action": "list_docs", "session_id": "s-1", "client_name": "codex"}),
    ] {
        let mut input: MemoryInput = serde_json::from_value(ask.clone()).unwrap();
        let action = input.action.clone();
        assert!(check(&action, &mut input).is_ok(), "{ask}");
        assert_eq!(input.status.as_deref(), ask["status"].as_str());
    }
}

/// What a search shows, its text and its structured answer.
async fn searched(tool: &MemoryTool, more: Value) -> (String, Value) {
    let result = tool.execute(call("search", more)).await.expect("a search");
    let answer = result.structured_content.clone().expect("structured");
    (text(&result), answer)
}

#[tokio::test]
async fn a_memory_search_holds_only_the_private_or_only_the_team_matches_asked_for() {
    // The docs' API answers with the same records, so both halves are held to it.
    let (tool, asked) = tool((0..40).map(|n| row(n, n % 4 != 0)).collect()).await;
    for (stated, shown, hidden) in [
        (true, "Private 0", "Team 0"),
        (false, "Team 0", "Private 0"),
    ] {
        let ask = json!({"query": "Team Private", "is_personal": stated, "limit": 5});
        let (text, answer) = searched(&tool, ask).await;
        for all in [&text, &answer.to_string()] {
            assert!(all.contains(shown), "{stated}: {all}");
            assert!(!all.contains(hidden), "{stated}: {all}");
            assert!(!all.contains("Private talk"), "{all}");
        }
        assert_eq!(answer["results"].as_array().unwrap().len(), 5);
        assert!(!text.contains("looked through"), "{text}");
    }
    let (_, answer) = searched(&tool, json!({"query": "Team Private", "limit": 25})).await;
    let both = answer["memory_results"].to_string();
    assert!(both.contains("Private 0") && both.contains("Team 0"));
    // Not told to the API, which would drop it.
    let searches: Vec<String> = (asked.lock().unwrap().iter())
        .filter(|asked| asked.starts_with('{'))
        .cloned()
        .collect();
    assert_eq!(searches.len(), 3, "{searches:?}");
    assert!(searches.iter().all(|asked| !asked.contains("personal")));
}

#[tokio::test]
async fn a_filtered_memory_search_reads_on_for_its_matches_and_says_where_it_stopped() {
    let searches = |asked: &Arc<Mutex<Vec<String>>>| {
        let asked = asked.lock().unwrap();
        asked.iter().filter(|asked| asked.starts_with('{')).count()
    };
    let ask = json!({"query": "zebra", "is_personal": false, "limit": 5});
    // The team's stand on the second page.
    let (found, asked) = tool((0..500).map(|n| row(n, n < 150)).collect()).await;
    let (text, answer) = searched(&found, ask.clone()).await;
    assert_eq!(answer["memory_results"].as_array().unwrap().len(), 5);
    assert!(!text.contains("looked through"), "{text}");
    assert_eq!(searches(&asked), 2);
    // They stand deeper than it reads.
    let (deep, asked) = tool((0..500).map(|n| row(n, n < 400)).collect()).await;
    let (text, answer) = searched(&deep, ask.clone()).await;
    assert_eq!(answer["memory_results"], json!([]));
    assert_eq!(answer["looked_through"], 300);
    assert!(text.contains("Only the best 300 matches"), "{text}");
    assert_eq!(searches(&asked), 3);
    // There are none: nothing more to look for.
    let (none, asked) = tool((0..40).map(|n| row(n, true)).collect()).await;
    let (text, _) = searched(&none, ask).await;
    assert!(!text.contains("looked through"), "{text}");
    assert_eq!(searches(&asked), 1);
}

#[tokio::test]
async fn a_match_that_does_not_say_whose_it_is_is_shown_as_neither() {
    let mut unmarked = row(1, false);
    unmarked.as_object_mut().unwrap().remove("is_personal");
    let (tool, _) = tool(vec![unmarked]).await;
    for (stated, shown) in [(json!(true), 0), (json!(false), 0), (Value::Null, 1)] {
        let ask = json!({"query": "zebra", "is_personal": stated});
        let (text, answer) = searched(&tool, ask).await;
        assert_eq!(answer["memory_results"].as_array().unwrap().len(), shown);
        assert_eq!(text.contains("Left out: 1 match "), shown == 0, "{text}");
    }
}

/// When the API can't read in time whose the hits are, it calls each private and
/// names no workspace. That is no answer to whose they are.
#[tokio::test]
async fn matches_whose_owner_the_api_could_not_read_are_counted_and_not_kept() {
    let unread = |n: usize| {
        let mut row = row(n, false);
        row["owner_unread"] = json!(true);
        row
    };
    let searches = |asked: &Arc<Mutex<Vec<String>>>| {
        let asked = asked.lock().unwrap();
        asked.iter().filter(|asked| asked.starts_with('{')).count()
    };
    let member = "csuc:v2:k:unread-owner-member".to_string();
    mcp_client::run_with_caller_cache_identity(member, || async {
        let (none_read, asked) = tool((0..250).map(unread).collect()).await;
        for (before, stated) in [(0, true), (1, false), (2, true)] {
            assert_eq!(searches(&asked), before);
            let ask = json!({"query": "zebra unread", "is_personal": stated});
            let (text, answer) = searched(&none_read, ask).await;
            assert_eq!(answer["memory_results"], json!([]), "{stated}");
            assert_eq!(answer["unmarked"], 100);
            assert!(text.contains("Left out: 100 matches"), "{text}");
            assert!(!text.contains("[MEMORY_CACHED]"), "{text}");
        }
        // The others are shown, and those left out are told.
        let mixed = (0..9).map(|n| if n < 3 { unread(n) } else { row(n, n < 5) });
        let (some_read, _) = tool(mixed.collect()).await;
        for (stated, shown) in [(true, 2), (false, 4)] {
            let ask = json!({"query": "zebra mixed", "is_personal": stated});
            let (text, answer) = searched(&some_read, ask).await;
            assert_eq!(answer["memory_results"].as_array().unwrap().len(), shown);
            assert!(text.contains("Left out: 3 matches"), "{text}");
        }
    })
    .await;
}

/// The API drops a type it does not know and lists all of them.
#[tokio::test]
async fn a_doc_or_diagram_type_that_does_not_exist_is_refused() {
    let (tool, asked) = tool(vec![row(1, false)]).await;
    for (action, name, known) in [
        ("list_docs", "doc_type", "Release-Notes"),
        ("team_docs", "doc_type", "retrospective"),
        ("list_diagrams", "diagram_type", "ER"),
        ("team_diagrams", "diagram_type", "mindmap"),
    ] {
        let refused = tool.execute(call(action, json!({name: "older_type"})));
        let refused = refused.await.expect_err("refused").to_string();
        assert!(refused.contains(action), "{refused}");
        assert!(
            refused.contains(&format!("{name} \"older_type\"")),
            "{refused}"
        );
        assert!(asked.lock().unwrap().is_empty(), "{action}");
        for (given, sent) in [(known, true), ("all", false)] {
            let listed = tool.execute(call(action, json!({name: given}))).await;
            listed.expect("a list");
            let paths = std::mem::take(&mut *asked.lock().unwrap());
            assert!(!paths.is_empty());
            for path in paths {
                assert_eq!(path.contains("type="), sent, "{action} {given}: {path}");
            }
        }
    }
    for given in ["on-call", "On Call", "on_call", "oncall"] {
        let listed = tool.execute(call("list_docs", json!({"doc_type": given})));
        listed.await.expect("a list");
        let paths = std::mem::take(&mut *asked.lock().unwrap());
        // The API knows it by these two.
        assert!(
            paths
                .iter()
                .all(|path| path.contains("=on_call") || path.contains("=oncall")),
            "{given}: {paths:?}"
        );
        assert!(!paths.is_empty(), "{given}");
    }
    // A name of a doc type is none of a diagram.
    let refused = tool.execute(call("list_diagrams", json!({"diagram_type": "story"})));
    assert!(refused.await.is_err());
}

#[tokio::test]
async fn a_kept_search_answers_only_the_same_audience() {
    let (tool, _) = tool((0..10).map(|n| row(n, n < 5)).collect()).await;
    let member = "csuc:v2:k:search-audience-member".to_string();
    mcp_client::run_with_caller_cache_identity(member, || async {
        for (stated, own, team) in [
            (Value::Null, true, true),
            (json!(true), true, false),
            (json!(false), false, true),
            (json!(true), true, false),
        ] {
            let ask = json!({"query": "zebra audience", "is_personal": stated});
            let (text, answer) = searched(&tool, ask).await;
            let shown = format!("{text}{answer}");
            assert_eq!(shown.contains("Private 0"), own, "{shown}");
            assert_eq!(shown.contains("Team 0"), team, "{shown}");
        }
    })
    .await;
}

#[tokio::test]
async fn a_task_made_without_a_priority_is_listed_as_the_medium_one_it_is_shown_as() {
    let mut rows: Vec<Value> = (0..12).map(|n| row(n, n % 3 == 0)).collect();
    rows[1]["priority"] = json!("high");
    rows[2]["priority"] = json!("medium");
    rows[3]["priority"] = json!("low");
    for (action, medium, every) in [("list_tasks", 10, 12), ("team_tasks", 7, 8)] {
        for (asked, expected) in [
            ("medium", medium),
            (" Medium ", medium),
            ("High", 1),
            ("all", every),
            ("", every),
        ] {
            let (tool, _) = tool(rows.clone()).await;
            let ask = json!({"priority": asked, "limit": 50});
            let result = tool.execute(call(action, ask)).await.expect("a list");
            let got = titles(&result);
            assert_eq!(got.len(), expected, "{action} {asked:?}: {got:?}");
        }
    }
    // With the caller's own ones alone, and page by page.
    let (tool, _) = tool(rows).await;
    let ask = json!({"priority": "medium", "is_personal": true, "limit": 2});
    let first = tool.execute(call("list_tasks", ask.clone())).await.unwrap();
    assert_eq!(titles(&first), ["Private 0000", "Private 0006"]);
    let mut ask = ask;
    ask["offset"] = json!(2);
    let second = tool.execute(call("list_tasks", ask)).await.unwrap();
    assert_eq!(titles(&second), ["Private 0009"]);
}

#[tokio::test]
async fn a_priority_no_item_can_have_is_refused() {
    for (action, name) in [
        ("list_tasks", "priority"),
        ("team_tasks", "priority"),
        ("list_todos", "todo_priority"),
        ("team_todos", "todo_priority"),
    ] {
        for unknown in ["P1", "high,urgent"] {
            let (tool, asked) = tool(vec![row(1, false)]).await;
            let refused = tool.execute(call(action, json!({ name: unknown })));
            let refused = refused.await.expect_err("no such priority").to_string();
            assert!(
                refused.contains("low, medium, high, urgent"),
                "{action}: {refused}"
            );
            assert!(asked.lock().unwrap().is_empty());
        }
    }
    let (tool, _) = tool(vec![row(1, false)]).await;
    let account = tool.execute(call("team_todos", json!({"scope": "account"})));
    assert!(account.await.is_err());
}

#[tokio::test]
async fn a_doc_withheld_from_a_page_does_not_end_the_list() {
    let mut rows: Vec<Value> = (0..300).map(|n| row(n, false)).collect();
    // One in the first page, and a whole page of them.
    rows[7]["withheld"] = json!(true);
    (100..200).for_each(|n| rows[n]["withheld"] = json!(true));
    let wanted: Vec<String> = (0..300)
        .filter(|n| *n != 7 && !(100..200).contains(n))
        .map(|n| format!("Team {n:04}"))
        .collect();
    let (tool, _) = tool(rows).await;
    for (action, own) in [
        ("list_docs", json!({"is_personal": false})),
        ("team_docs", json!({})),
    ] {
        let mut got = Vec::new();
        for offset in [0, 100] {
            // A team list merges at most a hundred rows of a workspace.
            if action == "team_docs" && offset > 0 {
                break;
            }
            let mut ask = call(action, own.clone());
            (ask["limit"], ask["offset"]) = (json!(100), json!(offset));
            let page = tool.execute(ask).await.expect("a page");
            assert_eq!(
                titles(&page).len(),
                if offset == 0 { 100 } else { 99 },
                "{action}"
            );
            got.extend(titles(&page));
        }
        got.sort();
        assert!(
            got.iter().all(|title| wanted.contains(title)),
            "{action}: {got:?}"
        );
        if action == "list_docs" {
            assert_eq!(got, wanted);
        }
    }
}

#[tokio::test]
async fn a_doc_search_that_was_cut_short_says_so() {
    let (tool, _) = tool((0..1_500).map(|n| row(n, true)).collect()).await;
    let ask = json!({"query": "zebra", "is_personal": false});
    let listed = tool.execute(call("list_docs", ask.clone())).await.unwrap();
    let answer = listed.structured_content.as_ref().unwrap();
    assert_eq!(answer["looked_through"], 1_000, "{answer}");
    let listed = text(&listed);
    assert!(listed.contains("Only the first 1,000 docs"), "{listed}");
    let (found, answer) = searched(&tool, ask).await;
    assert_eq!(answer["docs_looked_through"], 1_000, "{answer}");
    assert!(found.contains("Only the first 1,000 docs"), "{found}");
}

#[tokio::test]
async fn an_offset_past_the_rows_looked_through_is_not_called_the_end() {
    let (tool, _) = tool((0..1_100).map(|n| row(n, n > 0)).collect()).await;
    let ask = call("list_docs", json!({"is_personal": false, "offset": 5}));
    let said = text(&tool.execute(ask).await.expect("a list"));
    assert!(said.contains("may be more"), "{said}");
    assert!(!said.contains("ends before"), "{said}");
}
