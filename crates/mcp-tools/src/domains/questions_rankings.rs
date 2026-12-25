//! Rankings, in the `questions` tool: a decision asked in a sentence, and its
//! items in order with reasons and the workspace's records they rest on.
//!
//! An agent asks (`rank`), reads the answer (`ranking`), and tells the
//! person. The choice is the person's: `choose` without a title only shows
//! the decision it would save, and with one says whose decision it becomes.
//! Everything an answer shows was written by people or a model, so it is put
//! on lines of its own that cannot pass for the tool's.

use std::time::Duration;

use mcp_client::rankings::{MOST_RANKING_QUESTION_CHARS, RANKED_KINDS};
use mcp_client::{ContextStreamClient, NewChoice, NewRanking};
use mcp_types::{tool::ToolResult, Error, Result};
use serde_json::{json, Map, Value};
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    cut, explain, int_field, items, list_rows, non_empty, optional_uuid, text_field, QuestionsInput,
};
use crate::domains::display_title::one_line;

/// How long `rank` and `ranking` wait for the finished answer. Most rankings
/// take less; clients give a call up a minute.
const ANSWER_WAIT: Duration = Duration::from_secs(40);
/// Between two reads of an API that does not hold one.
const READ_AGAIN: Duration = Duration::from_millis(1500);
/// The most items a text lists; the structured result has all of them.
const MOST_ITEMS: usize = 10;
/// The most characters of a reason a text shows.
const REASON_CHARS: usize = 400;

const RANKING_ID_IS: &str = "the ranking's id (rank and rankings show it)";

/// The actions of this module.
pub(super) fn is_ranking_action(action: &str) -> bool {
    matches!(
        action,
        "rank" | "ranking" | "rankings" | "suggestions" | "choose" | "share"
    )
}

/// What a 404 for a path the API does not have means for these actions. It
/// does not say that saved questions are switched off: an API before choosing
/// and sharing still ranks.
pub(super) const NOT_HERE: &str = "This ContextStream API does not do this with rankings yet, or this is not a workspace you are a member of. Nothing was changed. Tell the person; the Decisions tab shows their rankings.";

fn ranking_id(raw: Option<&str>, action: &str) -> Result<Uuid> {
    optional_uuid(raw, "ranking_id", RANKING_ID_IS)?.ok_or_else(|| {
        Error::Validation(format!(
            "ranking_id is required for {action}: {RANKING_ID_IS}."
        ))
    })
}

/// Where the items come from: the options named beside the question, the rows
/// sent, or `source`.
fn ranked_from(input: &QuestionsInput) -> Result<Option<Value>> {
    let options: Vec<String> = input
        .options
        .iter()
        .flatten()
        .map(|option| one_line(option))
        .filter(|option| !option.is_empty())
        .collect();
    let has_rows = input.rows.as_ref().is_some_and(|rows| !rows.is_null());
    let source = input.source.as_ref().filter(|source| !source.is_null());
    if [!options.is_empty(), has_rows, source.is_some()]
        .into_iter()
        .filter(|given| *given)
        .count()
        > 1
    {
        return Err(Error::Validation(
            "rank takes one of options, rows and source, or none: then the question itself says what to rank."
                .to_string(),
        ));
    }
    if !options.is_empty() {
        if !(2..=8).contains(&options.len()) {
            return Err(Error::Validation(
                "options: name two to eight, a few words each. For a longer list send rows."
                    .to_string(),
            ));
        }
        return Ok(Some(json!({"kind": "options", "options": options})));
    }
    if has_rows {
        return Ok(Some(json!({"kind": "given"})));
    }
    let Some(source) = source else {
        return Ok(None);
    };
    let kind = text_field(source, &["kind"]).unwrap_or_default();
    if !RANKED_KINDS.contains(&kind) || matches!(kind, "options" | "given") {
        return Err(Error::Validation(format!(
            "source.kind for rank is tickets, todos, docs, decisions, issues (with repository_id) or table (with table_id), not {:?}.",
            one_line(kind)
        )));
    }
    let needs = match kind {
        "issues" => Some("repository_id"),
        "table" => Some("table_id"),
        _ => None,
    };
    let mut from = Map::from_iter([("kind".to_string(), json!(kind))]);
    if let Some(field) = needs {
        let id = optional_uuid(text_field(source, &[field]), field, "its id")?
            .ok_or_else(|| Error::Validation(format!("source of kind {kind} needs {field}.")))?;
        from.insert(field.to_string(), json!(id));
    }
    Ok(Some(Value::Object(from)))
}

fn new_ranking(input: &QuestionsInput, project_id: Option<Uuid>) -> Result<NewRanking> {
    let question = non_empty(input.question.as_deref())
        .map(one_line)
        .ok_or_else(|| {
            Error::Validation(
                "question is required for rank: the decision in one sentence, such as \"Which open tickets block the release?\"."
                    .to_string(),
            )
        })?;
    if question.chars().count() > MOST_RANKING_QUESTION_CHARS {
        return Err(Error::Validation(format!(
            "question: at most {MOST_RANKING_QUESTION_CHARS} characters. Put a list in rows and a comparison in options."
        )));
    }
    let from = ranked_from(input)?;
    let rows = match input.rows.as_ref().filter(|rows| !rows.is_null()) {
        Some(rows) => list_rows(rows)?,
        None => Vec::new(),
    };
    Ok(NewRanking {
        project_id,
        question,
        from,
        rows,
        for_all: input.for_all.unwrap_or(false),
    })
}

fn is_working(ranking: &Value) -> bool {
    matches!(
        text_field(ranking, &["status"]),
        Some("planning" | "reading" | "weighing")
    )
}

/// The ranking once it is finished, or as it stands when the wait is over or
/// a second read of it failed.
async fn finished(
    client: &ContextStreamClient,
    workspace: Option<Uuid>,
    id: Uuid,
    mut ranking: Value,
) -> Value {
    let until = Instant::now() + ANSWER_WAIT;
    let mut missed = false;
    while is_working(&ranking) && Instant::now() < until {
        let seen = text_field(&ranking, &["updated_at"]).map(str::to_string);
        let asked = Instant::now();
        match client.get_ranking(workspace, id, seen.as_deref()).await {
            Ok(mut read) => ranking = read["ranking"].take(),
            Err(_) if missed => return ranking,
            Err(_) => missed = true,
        }
        // An API that holds the read answers when there is news. Any other
        // answers at once, and is not asked in a rush.
        if is_working(&ranking)
            && text_field(&ranking, &["updated_at"]) == seen.as_deref()
            && asked.elapsed() < READ_AGAIN
        {
            tokio::time::sleep(READ_AGAIN).await;
        }
    }
    ranking
}

/// The choice to save: what the person confirmed, and the draft's other
/// options. What the team may not read is left out of a team's decision.
fn confirmed(input: &QuestionsInput, key: &str, title: &str, draft: &Value) -> Result<NewChoice> {
    let team = input.team.ok_or_else(|| {
        Error::Validation(
            "team is required to save a choice: true makes it the team's decision (everyone who reads the project), false keeps it the person's own. Ask the person which."
                .to_string(),
        )
    })?;
    let alternatives = items(draft, "alternatives")
        .iter()
        .filter(|other| !team || other["team_reads"] != json!(false))
        .filter_map(|other| {
            let option = text_field(other, &["option"])?;
            Some(match text_field(other, &["rejected_reason"]) {
                Some(reason) => json!({"option": option, "rejected_reason": reason}),
                None => json!({"option": option}),
            })
        })
        .collect();
    let mut follow_up = Map::new();
    if let Some(day) = non_empty(input.review_on.as_deref()) {
        follow_up.insert("review_on".to_string(), json!(day));
    }
    if let Some(expected) = non_empty(input.expected.as_deref()) {
        follow_up.insert("expected".to_string(), json!(expected));
    }
    Ok(NewChoice {
        key: key.to_string(),
        title: title.to_string(),
        why: non_empty(input.why.as_deref())
            .or_else(|| text_field(draft, &["why"]))
            .unwrap_or_default()
            .to_string(),
        alternatives,
        team,
        follow_up: (!follow_up.is_empty()).then_some(Value::Object(follow_up)),
    })
}

/// Run one of this module's actions.
pub(super) async fn run(
    client: &ContextStreamClient,
    action: &str,
    workspace: Option<Uuid>,
    project: Option<Uuid>,
    input: &QuestionsInput,
) -> Result<ToolResult> {
    let told = |error: Error| explain(error, action, None, None);
    match action {
        "rank" => {
            let asked = new_ranking(input, project)?;
            let mut started = client
                .start_ranking(workspace, &asked)
                .await
                .map_err(told)?;
            let mut ranking = started["ranking"].take();
            if let Some(id) = text_field(&ranking, &["id"]).and_then(|id| id.parse().ok()) {
                ranking = finished(client, workspace, id, ranking).await;
            }
            Ok(shown(ranking))
        }
        "ranking" => {
            let id = ranking_id(input.ranking_id.as_deref(), action)?;
            let mut read = client
                .get_ranking(workspace, id, None)
                .await
                .map_err(told)?;
            let ranking = finished(client, workspace, id, read["ranking"].take()).await;
            Ok(shown(ranking))
        }
        "rankings" => {
            let result = client
                .list_rankings(workspace, project)
                .await
                .map_err(told)?;
            Ok(ToolResult::with_structured(rankings_text(&result), result))
        }
        "suggestions" => {
            let result = client
                .suggest_decisions(workspace, project)
                .await
                .map_err(told)?;
            Ok(ToolResult::with_structured(
                suggestions_text(&result),
                result,
            ))
        }
        "choose" => {
            let id = ranking_id(input.ranking_id.as_deref(), action)?;
            let key = non_empty(input.key.as_deref()).ok_or_else(|| {
                Error::Validation(
                    "key is required for choose: the item's key in the ranking, such as i3."
                        .to_string(),
                )
            })?;
            let title = non_empty(input.title.as_deref()).map(one_line);
            if title.is_some() && input.team.is_none() {
                // Said before anything is read.
                confirmed(input, key, "", &Value::Null)?;
            }
            let mut drafted = client
                .draft_ranking_choice(workspace, id, key)
                .await
                .map_err(told)?;
            let draft = drafted["draft"].take();
            let Some(title) = title else {
                return Ok(ToolResult::with_structured(
                    draft_text(&draft, id, key),
                    json!({ "draft": draft, "saved": false }),
                ));
            };
            let choice = confirmed(input, key, &title, &draft)?;
            let made = client
                .choose_from_ranking(workspace, id, &choice)
                .await
                .map_err(told)?;
            Ok(ToolResult::with_structured(
                chosen_text(&made, choice.team),
                made,
            ))
        }
        _ => {
            let id = ranking_id(input.ranking_id.as_deref(), action)?;
            let shared = input.shared.unwrap_or(true);
            let result = client
                .share_ranking(workspace, id, shared)
                .await
                .map_err(told)?;
            Ok(ToolResult::with_structured(
                shared_text(&result, shared),
                result,
            ))
        }
    }
}

fn shown(ranking: Value) -> ToolResult {
    ToolResult::with_structured(ranking_text(&ranking), json!({ "ranking": ranking }))
}

fn quoted(value: &Value, key: &str) -> String {
    text_field(value, &[key]).map(one_line).unwrap_or_default()
}

/// A cited record: what it is, what it is called, and how it turned out.
fn source_line(source: &Value) -> Option<String> {
    let n = int_field(source, "n")?;
    let title = cut(&quoted(source, "title"), 160);
    let turned_out = match text_field(source, &["outcome"]) {
        Some("held") => "; it held up",
        Some("partly") => "; it partly held up",
        Some("failed") => "; it did not hold up",
        _ => "",
    };
    let id = text_field(source, &["id"])
        .map(|id| format!(", {}", one_line(id)))
        .unwrap_or_default();
    Some(format!(
        "[{n}] {title} ({}{id}{turned_out})",
        quoted(source, "kind")
    ))
}

fn ranking_text(ranking: &Value) -> String {
    let id = quoted(ranking, "id");
    let mut lines = vec![format!("Ranking {id}: {}", quoted(ranking, "question"))];
    let status = text_field(ranking, &["status"]).unwrap_or_default();
    match status {
        "failed" => {
            let why = quoted(ranking, "error");
            lines.push(format!(
                "It could not be answered{}",
                if why.is_empty() {
                    ".".to_string()
                } else {
                    format!(": {why}")
                }
            ));
            return lines.join("\n");
        }
        "choose" => {
            lines.push(
                "What to rank was unclear. Ask the person, then rank again with that source:"
                    .to_string(),
            );
            for choice in items(ranking, "choices") {
                lines.push(format!(
                    "- {}: source={}",
                    quoted(choice, "label"),
                    choice["from"]
                ));
            }
            return lines.join("\n");
        }
        _ => {}
    }
    let working = is_working(ranking);
    if working {
        lines.push(format!(
            "Still working ({}). Read it again with questions(action=\"ranking\", ranking_id=\"{id}\"); do not start another one.",
            quoted(ranking, "step")
        ));
    } else if let Some(summary) = text_field(ranking, &["summary"]) {
        lines.push(format!("Answer: {}", one_line(summary)));
    }
    let results = items(ranking, "results");
    let mut cited = std::collections::BTreeSet::new();
    for (place, item) in results.iter().take(MOST_ITEMS).enumerate() {
        let cites: Vec<i64> = items(item, "cites")
            .iter()
            .filter_map(Value::as_i64)
            .collect();
        cited.extend(cites.iter().copied());
        lines.push(format!(
            "{}. {} [{}] {}: {}{}",
            place + 1,
            cut(&quoted(item, "title"), 200),
            quoted(item, "key"),
            quoted(item, "verdict"),
            cut(&quoted(item, "why"), REASON_CHARS),
            cites.iter().map(|n| format!(" [{n}]")).collect::<String>()
        ));
    }
    if ranking["more"] == json!(true) && !working {
        lines.push(format!(
            "There were more items than one ranking weighs: this is the order of {}.",
            int_field(ranking, "total").unwrap_or(results.len() as i64)
        ));
    }
    if results.len() > MOST_ITEMS {
        lines.push(format!(
            "... and {} more in the structured result.",
            results.len() - MOST_ITEMS
        ));
    }
    let unweighed = items(ranking, "unweighed").len();
    if unweighed > 0 && !working {
        lines.push(format!(
            "{unweighed} could not be weighed, so they are in no place."
        ));
    }
    let sources: Vec<String> = items(ranking, "context")
        .iter()
        .filter(|source| int_field(source, "n").is_some_and(|n| cited.contains(&n)))
        .filter_map(source_line)
        .collect();
    if !sources.is_empty() {
        lines.push("Rests on:".to_string());
        lines.extend(sources);
    }
    if let Some(chosen) = ranking.get("chosen").filter(|chosen| !chosen.is_null()) {
        lines.push(format!(
            "Decided: {} (decision {}).",
            quoted(chosen, "title"),
            quoted(chosen, "decision_id")
        ));
    } else if status == "done" && !results.is_empty() {
        lines.push(format!(
            "The choice is the person's. Once they say which: questions(action=\"choose\", ranking_id=\"{id}\", key=\"<key>\") shows the decision it would save."
        ));
    }
    lines.join("\n")
}

fn rankings_text(result: &Value) -> String {
    let rankings = items(result, "rankings");
    if rankings.is_empty() {
        return "No rankings yet. questions(action=\"rank\", question=\"...\") asks one."
            .to_string();
    }
    let mut lines = vec![format!("{} recent rankings, newest first:", rankings.len())];
    for ranking in rankings {
        let top = items(ranking, "top")
            .first()
            .map(|top| format!("; first: {}", cut(&quoted(top, "title"), 120)))
            .unwrap_or_default();
        let chosen = ranking
            .get("chosen")
            .filter(|chosen| !chosen.is_null())
            .map(|chosen| format!("; decided: {}", cut(&quoted(chosen, "title"), 120)))
            .unwrap_or_default();
        let by = ranking
            .get("sharing")
            .filter(|sharing| sharing["shared"] == json!(true))
            .map(|sharing| match text_field(sharing, &["by"]) {
                Some(by) => format!("; shared by {}", one_line(by)),
                None => "; shared with the project".to_string(),
            })
            .unwrap_or_default();
        lines.push(format!(
            "- {} ({}, {}){top}{chosen}{by}",
            quoted(ranking, "question"),
            quoted(ranking, "status"),
            quoted(ranking, "id")
        ));
    }
    lines.join("\n")
}

fn suggestions_text(result: &Value) -> String {
    let suggestions = items(result, "suggestions");
    if suggestions.is_empty() {
        return if result["pending"] == json!(true) {
            "Suggestions are being written. Ask again in a minute.".to_string()
        } else {
            "Nothing to suggest yet. Ask your own: questions(action=\"rank\", question=\"...\")."
                .to_string()
        };
    }
    let mut lines = vec!["Worth deciding next:".to_string()];
    for suggestion in suggestions {
        // A set kept from before has no question for a ranking: then its own.
        let ask = text_field(suggestion, &["rank"])
            .or_else(|| text_field(suggestion, &["ask"]))
            .map(one_line)
            .unwrap_or_default();
        lines.push(format!("- {ask} Why: {}", quoted(suggestion, "why")));
    }
    lines
        .push("Rank one with questions(action=\"rank\", question=\"<the question>\").".to_string());
    lines.join("\n")
}

fn draft_text(draft: &Value, id: Uuid, key: &str) -> String {
    let mut lines = vec![
        "Nothing is saved yet. Choosing this would save:".to_string(),
        format!("Decision: {}", quoted(draft, "title")),
        format!("Why: {}", quoted(draft, "why")),
    ];
    for other in items(draft, "alternatives") {
        let reason = text_field(other, &["rejected_reason"])
            .map(|reason| format!(": {}", cut(&one_line(reason), REASON_CHARS)))
            .unwrap_or_default();
        lines.push(format!("Not chosen: {}{reason}", quoted(other, "option")));
    }
    if draft["team_reads"] == json!(false) {
        lines.push(
            "Not everyone in the team may read the item itself: keep it the person's own, or word it so that it says nothing they may not know."
                .to_string(),
        );
    }
    let closed = items(draft, "rests_on")
        .iter()
        .filter(|record| record["team_reads"] == json!(false))
        .count();
    if closed > 0 {
        lines.push(format!(
            "It rests on {closed} the team may not read; a team's decision does not name them."
        ));
    }
    if let Some(before) = draft.get("replaces").filter(|before| !before.is_null()) {
        lines.push(format!(
            "It would replace what was chosen before: {}",
            quoted(before, "title")
        ));
    }
    lines.push(format!(
        "Show this to the person. When they agree: questions(action=\"choose\", ranking_id=\"{id}\", key=\"{}\", title=\"...\", why=\"...\", team=true for everyone who reads the project or false for them alone).",
        one_line(key)
    ));
    lines.join("\n")
}

fn chosen_text(made: &Value, team: bool) -> String {
    let chosen = &made["chosen"];
    let mut text = format!(
        "{}: {} (decision {}). {}",
        if made["already"] == json!(true) {
            "It was decided already"
        } else {
            "Decided"
        },
        quoted(chosen, "title"),
        quoted(chosen, "decision_id"),
        if team {
            "The team sees it, and agents follow it from their next message."
        } else {
            "Only the person sees it."
        }
    );
    if text_field(made, &["replaced"]).is_some() {
        text.push_str(" It replaces what was chosen before.");
    }
    if let Some(left_out) = int_field(made, "left_out").filter(|n| *n > 0) {
        text.push_str(&format!(
            " {left_out} records the team may not read are not named in it."
        ));
    }
    if text_field(made, &["follow_up_status"]) == Some("failed") {
        text.push_str(" The day to look at it again was not saved: set it on the decision's page.");
    }
    text
}

fn shared_text(result: &Value, asked: bool) -> String {
    let id = quoted(&result["ranking"], "id");
    if let Some(closed) = result.get("closed").filter(|closed| !closed.is_null()) {
        let mut names: Vec<String> = items(closed, "records")
            .iter()
            .map(|record| format!("{} ({})", quoted(record, "title"), quoted(record, "kind")))
            .collect();
        if let Some(list) = text_field(closed, &["list"]) {
            names.push(format!("the {} it ranked", one_line(list)));
        }
        return format!(
            "Nothing was shared: not everyone in the project may read {}. Rank again with for_all=true to weigh only what everyone may read, then share that.",
            names.join("; ")
        );
    }
    if asked {
        format!("Ranking {id} is shared: everyone who reads its project sees it in Decisions and can say what they would choose.")
    } else {
        format!("Ranking {id} is the person's own again.")
    }
}

/// What to do about a refusal, for the codes of these routes.
pub(super) fn advice(status: u16, message: &str, code: Option<&str>) -> Option<&'static str> {
    match (status, code) {
        (404, _) if message.to_ascii_lowercase().contains("no such ranking") => Some(
            "A ranking nobody chose from or shared is kept for seven days, and only its maker sees it until it is shared. questions(action=\"rankings\") lists what is there.",
        ),
        (403, Some("NOT_YOURS")) => {
            Some("Tell the person who asked for it, or let this person say what they would choose in the Decisions tab.")
        }
        (409, Some("NOT_FINISHED")) => {
            Some("Read it with questions(action=\"ranking\") until it is done, then share it.")
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "questions_rankings_tests.rs"]
mod tests;
