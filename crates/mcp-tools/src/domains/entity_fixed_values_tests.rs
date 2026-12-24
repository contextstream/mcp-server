//! The entity tool names each kind's fixed values (ticket 872d0f37): an agent
//! sent status "planned" for an experiment, a release's status, because the
//! tool named no kind's statuses.
//!
//! Every kind's status values are advertised, and the other fixed values that
//! agents guessed wrong: severity, priority, likelihood, impact, unit, kind.
//! The lists below are the API's own: each kind's `EnumField`
//! table (and the ticket constants) in its handlers, the values a refusal
//! names (file and table named per field). Synonyms the API also reads are
//! not offered. The API is another repository, so this test cannot call its
//! parsers: it pins the values the tool advertises, and a change to the API's
//! lists has to be made here on purpose.

use super::*;
use mcp_client::ContextStreamClient;
use mcp_types::Config;
use std::sync::Arc;

/// (kind as the description names it, [(field, values, where the API parses it)]).
type Pinned = (
    &'static str,
    &'static [(&'static str, &'static [&'static str], &'static str)],
);

const API_FIXED_VALUES: &[Pinned] = &[
    (
        "ticket",
        &[
            (
                "kind",
                &["bug", "feature", "task", "chore", "incident", "epic"],
                "handlers/tickets.rs KINDS",
            ),
            (
                "priority",
                &["low", "medium", "high", "urgent"],
                "handlers/tickets.rs PRIORITIES",
            ),
            (
                "status",
                &[
                    "open",
                    "in_progress",
                    "blocked",
                    "in_review",
                    "resolved",
                    "closed",
                    "cancelled",
                ],
                "handlers/tickets.rs STATUSES",
            ),
        ],
    ),
    (
        "handoff",
        &[(
            "status",
            &["draft", "pending", "accepted", "completed", "cancelled"],
            "handlers/handoffs.rs STATUS",
        )],
    ),
    (
        "incident",
        &[
            (
                "severity",
                &["sev1", "sev2", "sev3", "sev4"],
                "handlers/incidents.rs SEVERITY",
            ),
            (
                "status",
                &[
                    "detected",
                    "investigating",
                    "mitigated",
                    "resolved",
                    "postmortem_pending",
                    "closed",
                ],
                "handlers/incidents.rs STATUS",
            ),
        ],
    ),
    (
        "release",
        &[(
            "status",
            &[
                "planned",
                "in_progress",
                "released",
                "rolled_back",
                "cancelled",
            ],
            "handlers/releases.rs STATUS",
        )],
    ),
    (
        "experiment",
        &[(
            "status",
            &[
                "draft",
                "running",
                "paused",
                "completed",
                "shipped",
                "discarded",
            ],
            "handlers/experiments.rs STATUS (planned is also read, as draft; not offered)",
        )],
    ),
    (
        "goal/key_result",
        &[(
            "status",
            &[
                "draft",
                "active",
                "on_track",
                "at_risk",
                "off_track",
                "achieved",
                "missed",
                "cancelled",
            ],
            "handlers/goals.rs GOAL_STATUS (goals and key results)",
        )],
    ),
    (
        "key_result",
        &[(
            "unit",
            &["number", "percent", "currency", "boolean"],
            "handlers/goals.rs KR_UNIT",
        )],
    ),
    (
        "sprint",
        &[(
            "status",
            &["planned", "active", "completed", "cancelled"],
            "handlers/sprints.rs STATUS",
        )],
    ),
    (
        "review",
        &[
            (
                "kind",
                &[
                    "pr",
                    "code",
                    "design",
                    "security",
                    "architecture",
                    "product",
                    "other",
                ],
                "handlers/reviews.rs KIND",
            ),
            (
                "status",
                &[
                    "requested",
                    "in_progress",
                    "changes_requested",
                    "approved",
                    "rejected",
                    "cancelled",
                ],
                "handlers/reviews.rs STATUS",
            ),
        ],
    ),
    (
        "risk",
        &[
            (
                "likelihood",
                &["rare", "unlikely", "possible", "likely", "almost_certain"],
                "handlers/risks.rs LIKELIHOOD",
            ),
            (
                "impact",
                &["negligible", "minor", "moderate", "major", "severe"],
                "handlers/risks.rs IMPACT",
            ),
            (
                "status",
                &[
                    "open",
                    "mitigating",
                    "accepted",
                    "transferred",
                    "avoided",
                    "closed",
                ],
                "handlers/risks.rs STATUS",
            ),
        ],
    ),
];

/// (kind, [(field, values)]), owned, to compare two tables.
type Table = Vec<(String, Vec<(String, Vec<String>)>)>;

fn tool() -> EntityTool {
    let session = Arc::new(mcp_session::SessionManager::new(
        ContextStreamClient::new(Config::default()),
        Config::default(),
    ));
    EntityTool::new(ContextStreamClient::new(Config::default()), session)
}

fn body_description() -> String {
    tool().input_schema()["properties"]["body"]["description"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The line of the description that is about `kind`: "- ticket: title*, ...".
/// Goals and key results share one.
fn line_of(body: &str, kind: &str) -> String {
    let start = match kind {
        "goal/key_result" | "key_result" => "- goal:".to_string(),
        kind => format!("- {kind}:"),
    };
    body.lines()
        .find(|line| line.starts_with(&start))
        .unwrap_or_else(|| panic!("no line for {kind}\n{body}"))
        .to_string()
}

#[test]
fn the_body_names_every_kinds_fixed_values_as_the_api_takes_them() {
    let body = body_description();
    for (kind, fields) in API_FIXED_VALUES {
        let line = line_of(&body, kind);
        for (field, values, source) in *fields {
            let expected = match *kind {
                "goal/key_result" => format!("Status of both: {}", values.join("|")),
                _ => format!("{field} ({}", values.join("|")),
            };
            assert!(
                line.contains(&expected),
                "{kind}: the body description must say `{expected}` (API: {source})\n{line}"
            );
        }
    }
    assert!(!body.contains('<'), "a value was not filled in: {body}");
}

#[test]
fn the_advertised_values_are_exactly_the_pinned_ones() {
    // Every kind and field the tool advertises is pinned here, so a value
    // added or dropped in the tool alone fails, as one changed in the API
    // alone must be changed here too.
    let advertised: Table = ENTITY_FIXED_VALUES
        .iter()
        .map(|(kind, fields)| {
            (
                kind.to_string(),
                fields
                    .iter()
                    .map(|(field, values)| {
                        (
                            field.to_string(),
                            values.iter().map(|v| v.to_string()).collect(),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    let pinned: Table = API_FIXED_VALUES
        .iter()
        .map(|(kind, fields)| {
            (
                kind.to_string(),
                fields
                    .iter()
                    .map(|(field, values, _)| {
                        (
                            field.to_string(),
                            values.iter().map(|v| v.to_string()).collect(),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    assert_eq!(advertised, pinned);
}

#[test]
fn an_experiment_is_never_offered_planned() {
    let body = body_description();
    let line = line_of(&body, "experiment");
    let experiment = line
        .split("status (")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap_or_default();
    assert!(!experiment.is_empty(), "{body}");
    assert!(
        !experiment.split('|').any(|value| value == "planned"),
        "{experiment}"
    );
}

/// The tool's definition as tools/list sends it, in o200k tokens: it is paid
/// for in every session, so its growth is a decision. Printed with
/// `--nocapture`.
#[test]
fn the_entity_tool_definition_stays_within_its_token_budget() {
    let tool = tool();
    let definition = serde_json::json!({
        "name": tool.metadata().name,
        "description": tool.metadata().description,
        "inputSchema": tool.input_schema(),
    })
    .to_string();
    let tokens = tiktoken_rs::o200k_base_singleton()
        .encode_ordinary(&definition)
        .len();
    let body_tokens = tiktoken_rs::o200k_base_singleton()
        .encode_ordinary(&body_description())
        .len();
    println!(
        "entity tool definition: {tokens} o200k tokens, {} bytes; body description {body_tokens} tokens",
        definition.len()
    );
    // 2,251 before the fixed values (ticket 872d0f37), 2,435 with every
    // kind's statuses and an incident's severity.
    assert!(tokens <= 2_500, "{tokens} tokens");
}
