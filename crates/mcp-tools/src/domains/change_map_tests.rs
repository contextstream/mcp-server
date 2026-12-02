//! Tests of the change map on a small call graph answered from a table.

use super::*;
use std::sync::Mutex;

fn hit(path: &str, line: u64, name: &str, kind: &str, head: &str) -> IndexHit {
    IndexHit {
        file_path: path.to_string(),
        start_line: line,
        end_line: 0,
        name: name.to_string(),
        kind: kind.to_string(),
        head: head.to_string(),
    }
}

fn node(id: &str) -> GraphNode {
    let (path, name) = id.split_once("::").unwrap();
    GraphNode {
        id: id.to_string(),
        name: name.rsplit('.').next().unwrap().to_string(),
        file_path: path.to_string(),
        signature: format!("func {name}("),
    }
}

/// A source that answers from tables and records what it was asked.
#[derive(Default)]
struct Table {
    semantic: Vec<(&'static str, Vec<IndexHit>)>,
    keyword: Vec<(&'static str, Vec<IndexHit>)>,
    neighbors: Vec<(&'static str, Neighbors)>,
    type_users: Vec<(&'static str, Vec<GraphNode>)>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl MapSource for Table {
    async fn semantic(&self, query: &str, _limit: usize) -> Vec<IndexHit> {
        self.asked.lock().unwrap().push(format!("semantic:{query}"));
        self.semantic
            .iter()
            .find(|(needle, _)| query.contains(needle))
            .map(|(_, rows)| rows.clone())
            .unwrap_or_default()
    }

    async fn keyword(&self, query: &str, _limit: usize) -> Vec<IndexHit> {
        self.asked.lock().unwrap().push(format!("keyword:{query}"));
        self.keyword
            .iter()
            .find(|(needle, _)| query.contains(needle))
            .map(|(_, rows)| rows.clone())
            .unwrap_or_default()
    }

    async fn neighbors(&self, function_id: &str) -> Neighbors {
        self.asked
            .lock()
            .unwrap()
            .push(format!("neighbors:{function_id}"));
        self.neighbors
            .iter()
            .find(|(id, _)| *id == function_id)
            .map(|(_, neighbors)| neighbors.clone())
            .unwrap_or_default()
    }

    async fn type_users(&self, type_id: &str) -> Vec<GraphNode> {
        self.asked.lock().unwrap().push(format!("type:{type_id}"));
        self.type_users
            .iter()
            .find(|(id, _)| *id == type_id)
            .map(|(_, users)| users.clone())
            .unwrap_or_default()
    }
}

const REQUEST: &str = "Add a \"Require review\" option to release rules. When it is on, a release can only be published after a review, and every way of publishing a release must respect it. Leave drafts alone and skip the changelog. Add tests.";

/// Three ways to publish (web, API, scheduler) all go through `CheckPublish`
/// and `Publish`; the searches find the API's checker, a rule helper and an
/// unrelated function.
fn publishing_table() -> Table {
    let callers_of_check = vec![
        node("routers/api/release.go::checkPublishable"),
        node("routers/web/release.go::PublishRelease"),
        node("services/schedule/publish.go::runScheduled"),
        node("services/release/check_test.go::TestCheckPublish"),
    ];
    Table {
        semantic: vec![
            (
                "option to release rules",
                vec![
                    hit("options/locale/locale_fr-FR.json", 10, "", "", ""),
                    hit("docs/rules.md", 1, "", "", ""),
                    hit(
                        "models/release/rule.go",
                        20,
                        "ReleaseRule",
                        "type",
                        "type ReleaseRule struct {",
                    ),
                    hit("migrations/v12/rule.go", 9, "ReleaseRule", "type", ""),
                    hit("migrations/v11/rule.go", 9, "ReleaseRule", "type", ""),
                    hit("templates/release/rules.tmpl", 1, "", "function", ""),
                ],
            ),
            (
                "every way of publishing",
                vec![
                    hit(
                        "routers/api/release.go",
                        40,
                        "checkPublishable",
                        "function",
                        "func checkPublishable(ctx *APIContext) bool {",
                    ),
                    hit(
                        "services/release/rules.go",
                        12,
                        "RuleAllows",
                        "method",
                        "func (r *Rule) RuleAllows(kind Kind) bool {",
                    ),
                    hit(
                        "services/mirror/sync.go",
                        88,
                        "syncReleases",
                        "function",
                        "func syncReleases() {",
                    ),
                    hit(
                        "services/mirror/push.go",
                        30,
                        "pushMirror",
                        "function",
                        "func pushMirror() {",
                    ),
                    hit(
                        "tests/integration/release_test.go",
                        55,
                        "TestPublishRelease",
                        "function",
                        "func TestPublishRelease(t *testing.T) {",
                    ),
                ],
            ),
        ],
        keyword: vec![(
            "func CheckPublish(",
            vec![IndexHit {
                end_line: 229,
                ..hit(
                    "services/release/check.go",
                    140,
                    "CheckPublish",
                    "function",
                    "func CheckPublish(",
                )
            }],
        )],
        neighbors: vec![
            (
                "routers/api/release.go::checkPublishable",
                Neighbors {
                    callees: vec![
                        node("services/release/check.go::CheckPublish"),
                        node("modules/log/log.go::Error"),
                    ],
                    callers: vec![node("routers/api/release.go::PublishRelease")],
                },
            ),
            (
                "services/release/rules.go::Rule.RuleAllows",
                Neighbors {
                    callees: vec![node("modules/log/log.go::Error")],
                    callers: vec![node("services/release/check.go::CheckPublish")],
                },
            ),
            (
                "services/release/check.go::CheckPublish",
                Neighbors {
                    callees: vec![node("services/release/rules.go::Rule.RuleAllows")],
                    callers: callers_of_check,
                },
            ),
            (
                "routers/web/release.go::PublishRelease",
                Neighbors {
                    callees: vec![
                        node("services/release/check.go::CheckPublish"),
                        node("services/release/publish.go::Publish"),
                        node("modules/log/log.go::Error"),
                    ],
                    callers: vec![],
                },
            ),
            (
                "services/schedule/publish.go::runScheduled",
                Neighbors {
                    callees: vec![
                        node("services/release/check.go::CheckPublish"),
                        node("services/release/publish.go::Publish"),
                        node("modules/log/log.go::Error"),
                    ],
                    callers: vec![],
                },
            ),
        ],
        type_users: vec![(
            "models/release/rule.go::ReleaseRule",
            vec![
                node("routers/web/settings/rules.go::RulesPost"),
                node("models/release/rule_test.go::TestRule"),
            ],
        )],
        asked: Mutex::default(),
    }
}

#[test]
fn only_change_requests_get_a_map() {
    assert!(looks_like_change_request(REQUEST));
    assert!(looks_like_change_request(
        "Fix the retry loop in the webhook sender so failed deliveries back off"
    ));
    // A question, a short remark and a request with nothing to search with.
    assert!(!looks_like_change_request(
        "How does the webhook sender decide when a delivery has failed for good?"
    ));
    assert!(!looks_like_change_request("fix it"));
    assert!(!looks_like_change_request(
        "make it so that it is as it was"
    ));
}

#[test]
fn the_map_is_off_unless_the_connection_or_the_server_turns_it_on() {
    assert!(!setting(None, None));
    assert!(!setting(None, Some("off")));
    assert!(!setting(None, Some("")));
    assert!(setting(None, Some("on")));
    assert!(setting(None, Some(" TRUE ")));
    // The connection's own setting wins over the server's.
    assert!(setting(Some(true), None));
    assert!(!setting(Some(false), Some("on")));
}

#[test]
fn a_request_is_cut_into_sentences_and_clauses_without_what_to_leave_alone() {
    assert_eq!(
        clauses(REQUEST),
        vec![
            "Add a \"Require review\" option to release rules",
            "When it is on, a release can only be published after a review, and every way of publishing a release must respect it",
            "When it is on, a release can only be published after a review",
            "every way of publishing a release must respect it",
        ]
    );
    // Parentheses are dropped rather than searched as fragments; at most six.
    let cut = clauses("Change the merge check (squash, rebase or fast-forward only) for protected branches in the API.");
    assert_eq!(
        cut,
        vec!["Change the merge check for protected branches in the API"]
    );
    assert!(clauses("Fix it. Do it now.").is_empty());
}

#[test]
fn paths_outside_source_and_tests_are_left_out() {
    for path in [
        "options/locale/locale_fr-FR.json",
        "templates/swagger/v1.generated.json",
        "vendor/x/y.go",
        "docs/guide.md",
        "go.sum",
        "services/migrations/_mock_data/x/GET_pulls",
        "web/dist/app.min.js",
    ] {
        assert_eq!(path_role(path), PathRole::Other, "{path}");
    }
    for path in [
        "tests/integration/pull_test.go",
        "services/pull/check_test.go",
        "web/src/a.test.ts",
        "app/test_models.py",
    ] {
        assert_eq!(path_role(path), PathRole::Test, "{path}");
    }
    for path in [
        "services/pull/check.go",
        "templates/repo/settings.tmpl",
        "src/lib.rs",
    ] {
        assert_eq!(path_role(path), PathRole::Code, "{path}");
    }
}

#[test]
fn a_go_method_is_named_by_its_receiver_in_the_graph() {
    let seed = |path: &str, name: &str, head: &str| Seed {
        hit: hit(path, 1, name, "method", head),
        score: 0.0,
        best_function_rank: 0,
    };
    assert_eq!(
        seed(
            "m/unit.go",
            "IsAllowed",
            "func (cfg *PullConfig) IsAllowed(style Style) bool {"
        )
        .graph_id(),
        "m/unit.go::PullConfig.IsAllowed"
    );
    assert_eq!(
        seed("m/unit.go", "Name", "func (PullConfig) Name() string {").graph_id(),
        "m/unit.go::PullConfig.Name"
    );
    assert_eq!(
        seed(
            "m/unit.go",
            "Merge",
            "func Merge(ctx context.Context) error {"
        )
        .graph_id(),
        "m/unit.go::Merge"
    );
    // Only Go: another language's first line is not read for a receiver.
    assert_eq!(
        seed("m/unit.rs", "func", "func (a *B) c()").graph_id(),
        "m/unit.rs::func"
    );
}

#[tokio::test]
async fn the_map_finds_the_shared_call_sites_and_every_path_through_them() {
    let table = publishing_table();
    let map = build(&table, REQUEST).await.expect("a map");

    // CheckPublish is called by both seeds' neighbourhoods; Publish is what the
    // callers of CheckPublish have in common. The logger, called by everything,
    // is in no seed's directory and is not a call site of this change.
    let shared: Vec<(&str, Option<(u64, u64)>)> = map
        .shared
        .iter()
        .map(|site| (site.node.id.as_str(), site.line))
        .collect();
    assert_eq!(
        shared,
        vec![
            ("services/release/check.go::CheckPublish", Some((140, 229))),
            ("services/release/publish.go::Publish", None),
        ]
    );
    // Every way of publishing, tests left out.
    let callers: Vec<&str> = map.shared[0]
        .callers
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(
        callers,
        vec![
            "routers/api/release.go::checkPublishable",
            "routers/web/release.go::PublishRelease",
            "services/schedule/publish.go::runScheduled",
        ]
    );
    let further: Vec<&str> = map.shared[0]
        .further_up
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(further, vec!["routers/api/release.go::PublishRelease"]);
    assert!(map.shared[1].further_up.is_empty());
    let publish_callers: Vec<&str> = map.shared[1]
        .callers
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(
        publish_callers,
        vec![
            "routers/web/release.go::PublishRelease",
            "services/schedule/publish.go::runScheduled",
        ]
    );

    // The two seeds the graph ties together stay. Of the two unrelated mirror
    // functions, neither is tied and neither was among the clause's two best.
    let entries: Vec<&str> = map.entries.iter().map(|e| e.hit.name.as_str()).collect();
    assert_eq!(entries, vec!["checkPublishable", "RuleAllows"]);

    // Old copies of the type under the same name (one per migration) are
    // stood for by the best-placed one.
    assert_eq!(map.types.len(), 1);
    assert_eq!(map.types[0].hit.name, "ReleaseRule");
    assert_eq!(map.types[0].hit.file_path, "models/release/rule.go");
    let users: Vec<&str> = map.types[0].users.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(users, vec!["RulesPost"]);

    let files: Vec<&str> = map.files.iter().map(|f| f.file_path.as_str()).collect();
    assert_eq!(files, vec!["templates/release/rules.tmpl"]);
    let tests: Vec<&str> = map.tests.iter().map(|t| t.file_path.as_str()).collect();
    assert_eq!(tests, vec!["tests/integration/release_test.go"]);
    assert_eq!(map.calling_tests, vec!["services/release/check_test.go"]);

    // The sentence that says what to leave alone was never searched.
    let asked = table.asked.lock().unwrap();
    assert!(!asked
        .iter()
        .any(|q| q.contains("drafts") || q.contains("changelog")));
    // The Go method was asked for by its receiver.
    assert!(asked.contains(&"neighbors:services/release/rules.go::Rule.RuleAllows".to_string()));
}

#[tokio::test]
async fn the_text_gives_paths_lines_and_callers_and_stays_within_its_limit() {
    let map = build(&publishing_table(), REQUEST).await.expect("a map");
    let text = render(&map);
    assert!(text.starts_with("[CHANGE_MAP] "));
    assert!(text.contains(
        "- services/release/check.go:140-229 CheckPublish <- called by: routers/api/release.go checkPublishable; routers/web/release.go PublishRelease; services/schedule/publish.go runScheduled"
    ));
    // What calls the callers: the API route above the API's checker.
    assert!(text.contains("\n  <- further up: routers/api/release.go PublishRelease\n"));
    // No line the index did not confirm.
    assert!(text.contains("- services/release/publish.go Publish <- called by: "));
    assert!(text.contains("- routers/api/release.go:40 checkPublishable <- called by: routers/api/release.go PublishRelease"));
    assert!(text.contains("- models/release/rule.go:20 ReleaseRule <- used by: routers/web/settings/rules.go RulesPost"));
    assert!(text.contains("Related files: templates/release/rules.tmpl:1"));
    assert!(text.contains(
        "Tests: tests/integration/release_test.go:55 TestPublishRelease; services/release/check_test.go"
    ));
    assert!(!text.contains("locale_fr-FR") && !text.contains("docs/rules.md"));
    assert!(text.len() <= MAX_RENDERED_CHARS);

    // A map too long for its limit ends on a whole line.
    let mut long = map.clone();
    for i in 0..400 {
        long.entries.push(EntryPoint {
            hit: hit(
                &format!("services/release/generated_name_{i}.go"),
                1,
                "F",
                "function",
                "",
            ),
            callers: vec![],
        });
    }
    let text = render(&long);
    assert!(text.len() <= MAX_RENDERED_CHARS);
    assert!(text
        .lines()
        .last()
        .unwrap()
        .starts_with("- services/release/generated_name_"));
}

#[tokio::test]
async fn no_map_when_the_searches_find_no_code() {
    let table = Table {
        semantic: vec![(
            "option to release rules",
            vec![hit("docs/rules.md", 1, "", "", "")],
        )],
        ..Table::default()
    };
    assert_eq!(build(&table, REQUEST).await, None);
    assert_eq!(build(&Table::default(), "fix it").await, None);
}
