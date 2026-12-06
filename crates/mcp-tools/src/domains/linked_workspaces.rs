//! Shared knowledge: knowledge from the workspaces linked to the one an agent works in.
//!
//! When workspaces are linked, the API also searches the linked workspaces the person can open.
//! It labels each linked hit with its workspace (`workspace_name`, `workspace_id` and
//! `linked: true`, on the item or in its `metadata`) and reports what it read in
//! `linked_workspaces`. These helpers show both, so an agent always knows which hits came from
//! another workspace, that they are read-only here, and how to search one of them fully.

use serde_json::Value;

/// The field of `item` (or of its `metadata`) named `key`.
fn field<'a>(item: &'a Value, key: &str) -> Option<&'a Value> {
    item.get(key)
        .or_else(|| item.get("metadata").and_then(|metadata| metadata.get(key)))
}

/// Whether the API marked `item` as read from a linked workspace.
pub(crate) fn is_linked(item: &Value) -> bool {
    field(item, "linked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The linked workspace `item` came from, by name, when it came from one.
pub(crate) fn linked_workspace_name(item: &Value) -> Option<&str> {
    if !is_linked(item) {
        return None;
    }
    field(item, "workspace_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// The linked workspace `item` came from, by id, when it came from one.
pub(crate) fn linked_workspace_id(item: &Value) -> Option<&str> {
    if !is_linked(item) {
        return None;
    }
    field(item, "workspace_id").and_then(Value::as_str)
}

/// `label`, followed by where a linked hit came from: `decision · from Product`.
pub(crate) fn label_with_workspace(label: &str, item: &Value) -> String {
    match linked_workspace_name(item) {
        Some(name) => format!("{label} · from {}", one_line(name)),
        None => label.to_string(),
    }
}

/// The `linked_workspaces` report of an API response (at its top or under `data`).
pub(crate) fn linked_workspaces(response: &Value) -> Vec<Value> {
    response
        .get("linked_workspaces")
        .or_else(|| {
            response
                .get("data")
                .and_then(|data| data.get("linked_workspaces"))
        })
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// One line per response that read linked workspaces: which, how many of their hits are shown,
/// which were not read, and how to search one fully. `None` when nothing linked was read.
pub(crate) fn linked_footer(response: &Value) -> Option<String> {
    let reports = linked_workspaces(response);
    if reports.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut ids = Vec::new();
    for report in &reports {
        let Some(name) = report.get("name").and_then(Value::as_str) else {
            continue;
        };
        let name = one_line(name);
        let hits = report.get("hits").and_then(Value::as_u64).unwrap_or(0);
        let status = report.get("status").and_then(Value::as_str).unwrap_or("ok");
        let mut notes = Vec::new();
        if report.get("include_code").and_then(Value::as_bool) == Some(false) {
            notes.push("no code".to_string());
        }
        let unread = match status {
            "ok" => None,
            "timed_out" => Some("not read in time"),
            "unavailable" => Some("not readable from this region"),
            _ => Some("not read"),
        };
        // An answer can read a workspace twice (memory search reads its docs apart); what one
        // read found still shows when the other did not finish.
        match unread {
            None => notes.push(format!("{hits} shown")),
            Some(why) if hits > 0 => notes.push(format!("{hits} shown; part {why}")),
            Some(why) => notes.push(why.to_string()),
        }
        parts.push(format!("{name} ({})", notes.join("; ")));
        if let Some(id) = report.get("workspace_id").and_then(Value::as_str) {
            ids.push(format!("{name}={id}"));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut text = format!(
        "[LINKED_WORKSPACES] Also searched the workspaces linked to this one: {}. \
         Their hits say \"from <workspace>\": read-only here, and only what you can open there.",
        parts.join(", ")
    );
    if !ids.is_empty() {
        text.push_str(&format!(
            " To search one fully, pass its workspace_id ({}).",
            ids.join(", ")
        ));
    }
    Some(text)
}

/// Whether `report` is the report of the workspace with this id (or, lacking ids, this name).
fn reports_workspace(report: &Value, id: Option<&str>, name: &str) -> bool {
    match (report.get("workspace_id").and_then(Value::as_str), id) {
        (Some(reported), Some(id)) => reported == id,
        _ => report
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|reported| one_line(reported) == one_line(name)),
    }
}

/// The `linked_workspaces` of an answer made from several reads (memory search reads its docs
/// apart from its memory), one report per workspace. A workspace one read could not read keeps
/// that read's status. `hits` counts the items of `shown` that came from the workspace, so the
/// footer says what the answer shows: a linked doc showed above "(0 shown)", the memory read's
/// count (#486). A workspace that only `shown` names is added as read.
pub(crate) fn answer_reports(reads: &[Vec<Value>], shown: &[&Value]) -> Vec<Value> {
    let mut reports: Vec<Value> = Vec::new();
    for report in reads.iter().flatten() {
        let Some(name) = report.get("name").and_then(Value::as_str) else {
            continue;
        };
        let id = report.get("workspace_id").and_then(Value::as_str);
        let status = report.get("status").and_then(Value::as_str).unwrap_or("ok");
        match reports
            .iter_mut()
            .find(|kept| reports_workspace(kept, id, name))
        {
            Some(kept) => {
                if status != "ok"
                    && kept.get("status").and_then(Value::as_str).unwrap_or("ok") == "ok"
                {
                    kept["status"] = Value::from(status);
                }
            }
            None => reports.push(report.clone()),
        }
    }
    for report in &mut reports {
        report["hits"] = Value::from(0);
    }
    for item in shown {
        let Some(name) = linked_workspace_name(item) else {
            continue;
        };
        let id = linked_workspace_id(item);
        match reports
            .iter_mut()
            .find(|kept| reports_workspace(kept, id, name))
        {
            Some(kept) => kept["hits"] = Value::from(kept["hits"].as_u64().unwrap_or(0) + 1),
            None => reports.push(serde_json::json!({
                "workspace_id": id, "name": name, "status": "ok", "hits": 1,
            })),
        }
    }
    reports
}

/// The code a search found in the workspaces linked to this one (the API's `linked_results` and
/// `linked_workspaces`): the `[LINKED_WORKSPACES]` line, then one line per hit naming its
/// workspace and project. Both go into the structured output too. Nothing when the search read no
/// linked workspace.
#[cfg(test)]
pub(crate) fn append_linked_code(
    text: &mut String,
    structured: &mut Value,
    linked_results: &[mcp_types::api::SearchResult],
    linked_workspaces: &[Value],
    verifier: Option<&crate::domains::search::RowVerifier>,
) -> Vec<String> {
    append_linked_code_in_format(
        text,
        structured,
        linked_results,
        linked_workspaces,
        verifier,
        None,
    )
}

/// [`append_linked_code`] in the answer's format: a `count` answer lists no
/// row and counts them per workspace; `paths` and `minimal` list where a row
/// is, with no code.
pub(crate) fn append_linked_code_in_format(
    text: &mut String,
    structured: &mut Value,
    linked_results: &[mcp_types::api::SearchResult],
    linked_workspaces: &[Value],
    verifier: Option<&crate::domains::search::RowVerifier>,
    format: Option<&str>,
) -> Vec<String> {
    let format = format.map(|format| format.trim().to_ascii_lowercase());
    let list_rows = format.as_deref() != Some("count");
    let row_text = !matches!(format.as_deref(), Some("count" | "paths" | "minimal"));
    let footer = linked_footer(&serde_json::json!({ "linked_workspaces": linked_workspaces }));
    // The compact answer lists verified rows even when no report names
    // their workspace; the complete answer needs a report to say anything.
    if footer.is_none() && (verifier.is_none() || linked_results.is_empty()) {
        return Vec::new();
    }
    // A workspace is the one its id names; a name alone decides only when
    // either side has no id.
    let report_holds = |report: &Value, id: Option<&str>, name: Option<&str>| match (
        report.get("workspace_id").and_then(Value::as_str),
        id,
    ) {
        (Some(reported), Some(id)) => reported == id,
        _ => match (report.get("name").and_then(Value::as_str), name) {
            (Some(reported), Some(name)) => one_line(reported) == one_line(name),
            _ => false,
        },
    };
    let report_name = |report: &Value| {
        report
            .get("name")
            .and_then(Value::as_str)
            .map(one_line)
            .filter(|name| !name.is_empty())
    };
    // With a `verifier` (the compact answer) a row is listed only when its
    // own text shows it is a match, with that line and its number: the API
    // ranks linked rows among themselves, so a row's score says nothing
    // about the query. What is returned is, per workspace, what there is to
    // say of it in one line.
    let mut listed = String::new();
    let mut hits = Vec::new();
    for hit in linked_results {
        let item = serde_json::json!({ "metadata": hit.metadata.clone().unwrap_or(Value::Null) });
        let id = linked_workspace_id(&item);
        let workspace = linked_workspace_name(&item)
            .map(one_line)
            .or_else(|| {
                linked_workspaces
                    .iter()
                    .find(|report| report_holds(report, id, None))
                    .and_then(report_name)
            })
            .unwrap_or_else(|| "a linked workspace".to_string());
        let project = item["metadata"]
            .get("project_name")
            .and_then(Value::as_str)
            .map(one_line)
            .filter(|name| !name.is_empty());
        let (line, snippet) = match verifier {
            Some(verifier) => match verifier.verified(hit) {
                Some(verified) => verified,
                None => continue,
            },
            None => (
                hit.start_line,
                hit.content
                    .as_deref()
                    .or(hit.snippet.as_deref())
                    .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
                    .map(|line| line.chars().take(140).collect::<String>())
                    .unwrap_or_default(),
            ),
        };
        // A row the server did not check against the query says so; one it
        // checked and found without the text says that.
        let check = crate::domains::search::row_check(hit.metadata.as_ref());
        let unverified = check == crate::domains::search::RowCheck::Unchecked;
        let location = match (hit.file_path.as_deref(), line) {
            (Some(path), Some(line)) => format!("{path}:{line}"),
            (Some(path), None) => path.to_string(),
            _ => hit.location.clone().unwrap_or_else(|| hit.id.clone()),
        };
        let source = linked_source(&workspace, project.as_deref(), id);
        let mark = match check {
            crate::domains::search::RowCheck::Unchecked => " [not checked against the query]",
            crate::domains::search::RowCheck::Lacks => " [does not hold the query text]",
            _ => "",
        };
        let snippet = if row_text { snippet } else { String::new() };
        if snippet.is_empty() {
            listed.push_str(&format!("  {location}  · {source}{mark}\n"));
        } else {
            listed.push_str(&format!("  {location}  {snippet}  · {source}{mark}\n"));
        }
        let mut entry = serde_json::json!({
            "workspace_id": id,
            "workspace_name": workspace,
            "project_name": project,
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
    // What there is to say of each linked workspace in the compact answer.
    // "No match" only when the workspace reported that it was read and the
    // API returned no row for it; a workspace that was not read, or shares
    // no code, is named as such; rows that were returned or counted and are
    // not listed are counted.
    let mut notes: Vec<String> = Vec::new();
    if verifier.is_some() {
        for report in linked_workspaces {
            let id = report.get("workspace_id").and_then(Value::as_str);
            let name = report_name(report);
            let label = match (&name, id) {
                (Some(name), _) => name.clone(),
                (None, Some(id)) => format!("id {}", one_line(id)),
                (None, None) => continue,
            };
            let returned = linked_results
                .iter()
                .filter(|hit| {
                    let item =
                        serde_json::json!({ "metadata": hit.metadata.clone().unwrap_or(Value::Null) });
                    report_holds(
                        report,
                        linked_workspace_id(&item),
                        linked_workspace_name(&item),
                    )
                })
                .count();
            let listed_rows = hits
                .iter()
                .filter(|hit| {
                    report_holds(
                        report,
                        hit["workspace_id"].as_str(),
                        hit["workspace_name"].as_str(),
                    )
                })
                .count();
            let reported = report.get("hits").and_then(Value::as_u64).unwrap_or(0) as usize;
            let status = report.get("status").and_then(Value::as_str);
            let unread = match status {
                Some("ok") | None => None,
                Some("timed_out") => Some("not read in time"),
                Some("unavailable") => Some("not readable from this region"),
                _ => Some("not read"),
            };
            let not_listed = reported.max(returned).saturating_sub(listed_rows);
            let said = if let Some(why) = unread {
                Some(why.to_string())
            } else if report.get("include_code").and_then(Value::as_bool) == Some(false) {
                Some("shares no code".to_string())
            } else if !list_rows && listed_rows > 0 {
                // A count answer: the matches are counted, not listed.
                Some(format!(
                    "{} match(es), not listed in this format",
                    listed_rows.max(reported)
                ))
            } else if returned == 0 && reported > 0 {
                // A count or paths answer: matches without rows.
                Some(format!("{reported} match(es), not listed in this format"))
            } else if not_listed > 0 {
                Some(format!("{not_listed} row(s) not shown"))
            } else if returned == 0 && status.is_none() {
                // Nothing says it was read.
                Some("no status reported".to_string())
            } else if returned == 0 {
                Some("no match".to_string())
            } else {
                None
            };
            if let Some(said) = said {
                notes.push(format!("linked workspace {label} ({said})"));
            }
        }
    }
    if !list_rows {
        hits.clear();
    }
    if list_rows && (verifier.is_none() || !hits.is_empty()) {
        text.push('\n');
        match (verifier, footer.as_deref()) {
            (None, Some(footer)) => text.push_str(footer),
            _ => text
                .push_str("[LINKED_WORKSPACES] Also found in linked workspaces (read-only here):"),
        }
        text.push('\n');
        text.push_str(&listed);
    }
    if let Some(object) = structured.as_object_mut() {
        object.insert("linked_results".to_string(), Value::Array(hits));
        object.insert(
            "linked_workspaces".to_string(),
            Value::Array(linked_workspaces.to_vec()),
        );
    }
    notes
}

/// Where a linked row is from, as its text says it: the workspace, with its
/// id when known (what reading that workspace fully takes; an answer that
/// goes out as its text alone sends nothing else of it), and the project.
fn linked_source(workspace: &str, project: Option<&str>, workspace_id: Option<&str>) -> String {
    let id = workspace_id
        .map(one_line)
        .filter(|id| !id.is_empty())
        .map(|id| format!(" (workspace_id {id})"))
        .unwrap_or_default();
    match project {
        Some(project) => format!("from {workspace}{id}, project {project}"),
        None => format!("from {workspace}{id}"),
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A linked row's text names its workspace's id, which the structured
    /// part carried and an answer that goes out as its text alone does not:
    /// it is what reading that workspace fully takes (round-3 review, S4).
    #[test]
    fn a_linked_row_names_its_workspace_id() {
        assert_eq!(
            linked_source("Product", Some("web"), Some("w-1")),
            "from Product (workspace_id w-1), project web"
        );
        assert_eq!(linked_source("Product", None, None), "from Product");
    }

    #[test]
    fn a_linked_hit_names_its_workspace_from_the_item_or_its_metadata() {
        let top = json!({"linked": true, "workspace_name": "Product", "workspace_id": "w-1"});
        let nested = json!({"metadata": {"linked": true, "workspace_name": "Design"}});
        let home = json!({"workspace_name": "Engineering"});
        assert_eq!(linked_workspace_name(&top), Some("Product"));
        assert_eq!(linked_workspace_id(&top), Some("w-1"));
        assert_eq!(linked_workspace_name(&nested), Some("Design"));
        assert_eq!(
            linked_workspace_name(&home),
            None,
            "only linked hits are labeled"
        );
        assert_eq!(
            label_with_workspace("decision", &top),
            "decision · from Product"
        );
        assert_eq!(label_with_workspace("decision", &home), "decision");
    }

    #[test]
    fn the_footer_names_each_linked_workspace_and_how_to_search_it() {
        let response = json!({"data": {"linked_workspaces": [
            {"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 2},
            {"workspace_id": "w-2", "name": "Design", "include_code": false, "status": "timed_out", "hits": 0},
        ]}});
        let footer = linked_footer(&response).expect("footer");
        assert!(footer.starts_with("[LINKED_WORKSPACES] Also searched the workspaces linked to this one: Product (2 shown), Design (no code; not read in time)."));
        assert!(footer
            .ends_with("To search one fully, pass its workspace_id (Product=w-1, Design=w-2)."));
        assert!(linked_footer(&json!({"results": []})).is_none());
        assert!(linked_footer(&json!({"linked_workspaces": []})).is_none());
    }

    #[test]
    fn an_answer_counts_what_it_shows_from_each_linked_workspace() {
        // #486: memory search showed a linked doc above "Product (0 shown)": the count was the
        // memory read's, and the doc came from the docs read.
        let memory = vec![
            json!({"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 0}),
            json!({"workspace_id": "w-2", "name": "Design", "include_code": true, "status": "ok", "hits": 1}),
        ];
        let docs = vec![
            json!({"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 1}),
            json!({"workspace_id": "w-2", "name": "Design", "include_code": true, "status": "timed_out", "hits": 0}),
            json!({"workspace_id": "w-3", "name": "Ops", "include_code": true, "status": "failed", "hits": 0}),
        ];
        let doc = json!({"id": "d-1", "linked": true, "workspace_name": "Product", "workspace_id": "w-1"});
        let decision = json!({"id": "n-1", "metadata": {"linked": true, "workspace_name": "Design", "workspace_id": "w-2"}});
        let own = json!({"id": "d-2", "workspace_id": "w-home"});
        let unreported =
            json!({"id": "d-3", "linked": true, "workspace_name": "Sales", "workspace_id": "w-4"});
        let reports = answer_reports(&[memory, docs], &[&doc, &decision, &own, &unreported]);
        let footer = linked_footer(&json!({"linked_workspaces": reports})).expect("footer");
        assert!(
            footer.starts_with("[LINKED_WORKSPACES] Also searched the workspaces linked to this one: Product (1 shown), Design (1 shown; part not read in time), Ops (not read), Sales (1 shown)."),
            "{footer}"
        );
        assert_eq!(reports.len(), 4);
        assert!(answer_reports(&[vec![], vec![]], &[&own]).is_empty());
    }

    #[test]
    fn linked_code_lists_each_hit_with_its_workspace_after_the_footer() {
        let hit = mcp_types::api::SearchResult {
            id: "h1".into(),
            file_path: Some("src/upload.rs".into()),
            start_line: Some(42),
            content: Some("\n  pub fn handle_upload(\n".into()),
            metadata: Some(json!({
                "linked": true,
                "workspace_name": "Product",
                "workspace_id": "w-1",
                "project_name": "api",
            })),
            ..Default::default()
        };
        let reports = vec![json!({
            "workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 1,
        })];
        let mut text = String::from("results\n");
        let mut structured = json!({"results": []});
        let hits = [hit];
        let without_match = append_linked_code(&mut text, &mut structured, &hits, &reports, None);
        assert!(without_match.is_empty());
        assert!(text.contains(
            "\n[LINKED_WORKSPACES] Also searched the workspaces linked to this one: Product (1 shown)."
        ));
        assert!(text.ends_with(
            "  src/upload.rs:42  pub fn handle_upload(  · from Product (workspace_id w-1), project api\n"
        ));
        assert_eq!(structured["linked_results"][0]["workspace_id"], "w-1");
        assert_eq!(structured["linked_results"][0]["project_name"], "api");
        assert_eq!(structured["linked_workspaces"][0]["name"], "Product");

        let mut untouched = String::from("results\n");
        let mut untouched_structured = json!({});
        append_linked_code(&mut untouched, &mut untouched_structured, &[], &[], None);
        assert_eq!(untouched, "results\n");
        assert_eq!(untouched_structured, json!({}));

        // The compact answer shows a linked row only when its own text holds
        // the query, with that line and its number.
        let verifier = crate::domains::search::RowVerifier::new(
            "handle_upload",
            crate::domains::search::SearchMode::Keyword,
        );
        let mut text = String::from("results\n");
        let mut structured = json!({"results": []});
        let without_match =
            append_linked_code(&mut text, &mut structured, &hits, &reports, Some(&verifier));
        assert!(without_match.is_empty());
        assert!(text.contains("[LINKED_WORKSPACES] Also found in linked workspaces"));
        // The row's content starts at line 42 with an empty line: the text
        // is on the next one.
        assert!(text.ends_with(
            "  src/upload.rs:43  pub fn handle_upload(  · from Product (workspace_id w-1), project api\n"
        ));
        assert_eq!(structured["linked_results"][0]["start_line"], 43);

        // A row that does not hold the query is not shown, whatever its
        // score: the workspace is named as searched without a match.
        let verifier = crate::domains::search::RowVerifier::new(
            "delete_account",
            crate::domains::search::SearchMode::Keyword,
        );
        let mut text = String::from("results\n");
        let mut structured = json!({"results": []});
        let without_match =
            append_linked_code(&mut text, &mut structured, &hits, &reports, Some(&verifier));
        // It was returned for the query, so it is not "no match".
        assert_eq!(
            without_match,
            vec!["linked workspace Product (1 row(s) not shown)".to_string()]
        );
        assert_eq!(text, "results\n");
        assert_eq!(structured["linked_results"], json!([]));
    }

    /// What the compact answer says of a linked workspace: "no match" only
    /// when the API returned no row for it; one that was not read, or shares
    /// no code, is named as such; matches counted without rows are counted.
    #[test]
    fn a_linked_workspace_is_never_called_no_match_for_another_reason() {
        let verifier = crate::domains::search::RowVerifier::new(
            "handle_upload",
            crate::domains::search::SearchMode::Keyword,
        );
        let reports = vec![
            json!({"workspace_id": "w-1", "name": "Product", "include_code": true, "status": "ok", "hits": 0}),
            json!({"workspace_id": "w-2", "name": "Design", "include_code": true, "status": "timed_out", "hits": 0}),
            json!({"workspace_id": "w-3", "name": "Legal", "include_code": false, "status": "ok", "hits": 0}),
            json!({"workspace_id": "w-4", "name": "Ops", "include_code": true, "status": "unavailable", "hits": 0}),
            json!({"workspace_id": "w-5", "name": "Data", "include_code": true, "status": "ok", "hits": 5}),
        ];
        let mut text = String::from("results\n");
        let mut structured = json!({"results": []});
        let notes = append_linked_code(&mut text, &mut structured, &[], &reports, Some(&verifier));
        assert_eq!(
            notes,
            vec![
                "linked workspace Product (no match)".to_string(),
                "linked workspace Design (not read in time)".to_string(),
                "linked workspace Legal (shares no code)".to_string(),
                "linked workspace Ops (not readable from this region)".to_string(),
                "linked workspace Data (5 match(es), not listed in this format)".to_string(),
            ]
        );
        assert_eq!(text, "results\n");
    }
}
