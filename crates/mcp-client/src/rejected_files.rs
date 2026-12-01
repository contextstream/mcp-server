//! Files the API completed an upload without because its database refused
//! them, and how a person is told about them.
//!
//! The API answers an upload that had refused files with the files it did
//! write and names the refused ones:
//! - a synchronous ingest answer: `files_rejected` (count),
//!   `files_rejected_paths` and `files_rejected_reasons`
//!   (`[{path, sqlstate, limit}]`);
//! - a raw ingest job's results: `files_rejected` (count),
//!   `files_rejected_limits` (`[{sqlstate, limit, files}]`, without paths) and,
//!   when the job reports paths, `paths.rejected` and `paths.rejected_reasons`.
//!
//! `limit` describes what a refused value hit (`{type, length, column}` for a
//! value longer than its field), never the value itself. An older API sends
//! none of these fields; every reader here then finds nothing.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// At most this many refused files are named in an answer or a note.
pub const REJECTED_EXAMPLES_MAX: usize = 10;

/// What a person reads for a refusal the API did not explain.
pub const GENERIC_REJECTION_REASON: &str = "the server could not store this file";

/// A path the API refused, with the reason in plain words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedFile {
    pub path: String,
    pub reason: String,
}

/// The refused files one ingest answer or job outcome reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rejections {
    /// How many files the answer says were refused. At least `named.len()`.
    pub count: usize,
    /// The refused files the answer names, each once.
    pub named: Vec<RejectedFile>,
    /// Reasons for refusals reported without paths (`files_rejected_limits`),
    /// with how many files each covers.
    pub unnamed_reasons: Vec<(String, usize)>,
}

impl Rejections {
    pub fn is_empty(&self) -> bool {
        self.count == 0 && self.named.is_empty()
    }

    /// Refused files the answer counted but did not name.
    pub fn unnamed(&self) -> usize {
        self.count.saturating_sub(self.named.len())
    }

    /// Keep only the named files this request sent. A path the request did not
    /// carry is not ours to settle; it still counts as refused.
    pub fn retain_sent<'a>(&mut self, sent: impl IntoIterator<Item = &'a String>) {
        let sent: std::collections::HashSet<&str> = sent.into_iter().map(String::as_str).collect();
        self.named.retain(|file| sent.contains(file.path.as_str()));
    }

    /// Add another answer's refusals (several batches or jobs of one run).
    pub fn extend(&mut self, other: Rejections) {
        let unnamed = self.unnamed() + other.unnamed();
        for file in other.named {
            if !self.named.iter().any(|known| known.path == file.path) {
                self.named.push(file);
            }
        }
        self.count = self.named.len() + unnamed;
        for (reason, files) in other.unnamed_reasons {
            match self
                .unnamed_reasons
                .iter_mut()
                .find(|(known, _)| *known == reason)
            {
                Some((_, count)) => *count += files,
                None => self.unnamed_reasons.push((reason, files)),
            }
        }
    }
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// A short token from the server (an encoding name), or nothing when it is
/// not plainly one.
fn plain_token(value: &str) -> Option<&str> {
    (value.len() <= 32
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then_some(value)
}

/// The reason a refused file was not indexed, in words a person reads: what
/// the refusal hit (`limit`) or, without one, its SQLSTATE class. Anything not
/// recognised reads [`GENERIC_REJECTION_REASON`].
pub fn reason_in_plain_words(sqlstate: Option<&str>, limit: Option<&Value>) -> String {
    let limit = limit.filter(|limit| limit.is_object());
    let field = |key: &str| limit.and_then(|limit| limit.get(key));
    let number = |key: &str| field(key).and_then(Value::as_u64);
    let text = |key: &str| non_empty_str(field(key));
    let sqlstate = sqlstate.map(str::trim);

    if field("type").is_some() || sqlstate == Some("22001") {
        return match number("length").filter(|length| *length > 0) {
            Some(length) => format!("a value is too long for a {length}-character field"),
            None => "a value is too long for its field".to_string(),
        };
    }
    if text("encoding").is_some() || sqlstate == Some("22021") {
        return match text("encoding").and_then(plain_token) {
            Some(encoding) => format!("it holds bytes that are not valid {encoding} text"),
            None => "it holds bytes that are not valid text".to_string(),
        };
    }
    if text("index").is_some() || number("max").is_some() || sqlstate == Some("54000") {
        return match (number("size"), number("max")) {
            (Some(size), Some(max)) => {
                format!("an entry is too large to index ({size} bytes, the most is {max})")
            }
            (None, Some(max)) => format!("an entry is larger than the {max} bytes the index takes"),
            _ => "an entry is too large to index".to_string(),
        };
    }
    if text("constraint").is_some() || sqlstate == Some("23514") {
        return "a value is outside what the index accepts".to_string();
    }
    if sqlstate == Some("23502") {
        return "a required value is missing".to_string();
    }
    GENERIC_REJECTION_REASON.to_string()
}

/// The refused files an ingest answer or a job outcome reports, read from the
/// answer itself and from its `results` object (a job outcome). An answer
/// without the fields (an older API) reports none.
pub fn parse_rejections(answer: &Value) -> Rejections {
    let mut rejections = Rejections::default();
    let mut count = 0usize;
    let mut reasons: Vec<(String, String)> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let sources = [Some(answer), answer.get("results")];
    for source in sources.into_iter().flatten() {
        if !source.is_object() {
            continue;
        }
        if let Some(files) = source.get("files_rejected").and_then(Value::as_u64) {
            count = count.max(usize::try_from(files).unwrap_or(usize::MAX));
        }
        let outcome = source.get("paths").filter(|paths| paths.is_object());
        for list in [
            source.get("files_rejected_reasons"),
            outcome.and_then(|paths| paths.get("rejected_reasons")),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        {
            for entry in list {
                let Some(path) = non_empty_str(entry.get("path")) else {
                    continue;
                };
                let reason =
                    reason_in_plain_words(non_empty_str(entry.get("sqlstate")), entry.get("limit"));
                reasons.push((path.to_string(), reason));
            }
        }
        for list in [
            source.get("files_rejected_paths"),
            outcome.and_then(|paths| paths.get("rejected")),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        {
            paths.extend(
                list.iter()
                    .filter_map(|path| non_empty_str(Some(path)))
                    .map(str::to_string),
            );
        }
        if let Some(limits) = source
            .get("files_rejected_limits")
            .and_then(Value::as_array)
        {
            // One list per source: refusals with the same reason add up. A
            // job answer may repeat its results' list; the first one counts.
            let mut summed: Vec<(String, usize)> = Vec::new();
            for entry in limits {
                let files = entry
                    .get("files")
                    .and_then(Value::as_u64)
                    .map(|files| usize::try_from(files).unwrap_or(usize::MAX))
                    .unwrap_or(1);
                let reason =
                    reason_in_plain_words(non_empty_str(entry.get("sqlstate")), entry.get("limit"));
                match summed.iter_mut().find(|(known, _)| *known == reason) {
                    Some((_, count)) => *count = count.saturating_add(files),
                    None => summed.push((reason, files)),
                }
            }
            if rejections.unnamed_reasons.is_empty() {
                rejections.unnamed_reasons = summed;
            }
        }
    }
    for (path, reason) in reasons {
        if !rejections.named.iter().any(|file| file.path == path) {
            rejections.named.push(RejectedFile { path, reason });
        }
    }
    for path in paths {
        if !rejections.named.iter().any(|file| file.path == path) {
            rejections.named.push(RejectedFile {
                path,
                reason: GENERIC_REJECTION_REASON.to_string(),
            });
        }
    }
    rejections.count = count.max(rejections.named.len());
    rejections
}

/// One sentence (two at most) for a person about files that could not be
/// indexed: how many, which (up to [`REJECTED_EXAMPLES_MAX`] of `named`) and
/// why, in plain words, plus `unnamed` refusals the server counted without
/// naming them (their reasons, when known, in `unnamed_reasons`). `None` when
/// there are none.
pub fn rejected_files_note(
    named: &[RejectedFile],
    unnamed: usize,
    unnamed_reasons: &[(String, usize)],
) -> Option<String> {
    let count = named.len() + unnamed;
    if count == 0 {
        return None;
    }
    let one = count == 1;
    let shown: Vec<String> = named
        .iter()
        .take(REJECTED_EXAMPLES_MAX)
        .map(|file| format!("{} ({})", file.path, file.reason))
        .collect();
    let mut note = format!(
        "{count} file{} could not be indexed, so searches do not cover {}",
        if one { "" } else { "s" },
        if one { "it" } else { "them" },
    );
    if !shown.is_empty() {
        let more = named.len() - shown.len();
        note.push_str(": ");
        note.push_str(&shown.join(", "));
        if more > 0 {
            note.push_str(&format!(" and {more} more"));
        }
    }
    if unnamed > 0 {
        if named.is_empty() {
            note.push_str(if one {
                "; the server did not say which"
            } else {
                "; the server did not say which ones"
            });
        } else {
            note.push_str(&format!(
                "; the server did not name {unnamed} other{}",
                if unnamed == 1 { "" } else { "s" }
            ));
        }
        if let Some((reason, _)) = unnamed_reasons.first() {
            note.push_str(&format!(" ({reason})"));
        }
    }
    note.push_str(if one {
        ". It is sent again when it changes."
    } else {
        ". They are sent again when they change."
    });
    Some(note)
}

/// The fields an index or ingest result carries for refused files:
/// `files_rejected` (all of them), `files_rejected_examples` (named, bounded),
/// `files_rejected_unnamed` (counted by the server without names, when there
/// are any) and `files_rejected_note`. Nothing is added when there are none,
/// so a result from a run without refusals is unchanged.
pub fn add_rejected_fields(
    result: &mut Value,
    named: &[RejectedFile],
    unnamed: usize,
    unnamed_reasons: &[(String, usize)],
) {
    let Some(note) = rejected_files_note(named, unnamed, unnamed_reasons) else {
        return;
    };
    let Some(object) = result.as_object_mut() else {
        return;
    };
    object.insert(
        "files_rejected".to_string(),
        Value::from(named.len() + unnamed),
    );
    object.insert(
        "files_rejected_examples".to_string(),
        serde_json::to_value(named.iter().take(REJECTED_EXAMPLES_MAX).collect::<Vec<_>>())
            .unwrap_or_default(),
    );
    if unnamed > 0 {
        object.insert("files_rejected_unnamed".to_string(), Value::from(unnamed));
    }
    object.insert("files_rejected_note".to_string(), Value::from(note));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A synchronous ingest answer from an API that names refused files.
    fn sync_answer_with_rejections() -> Value {
        json!({
            "project_id": "00000000-0000-0000-0000-000000000001",
            "files_received": 3,
            "files_indexed": 2,
            "files_accepted": 2,
            "files_skipped_newer_version": 0,
            "files_skipped_newer_version_paths": [],
            "files_rejected": 1,
            "files_rejected_paths": ["src/generated/table.rs"],
            "files_rejected_reasons": [{
                "path": "src/generated/table.rs",
                "sqlstate": "22001",
                "limit": {"type": "character varying", "length": 50, "column": "language"}
            }],
            "errors": 0,
            "status": "completed",
            "committed": true
        })
    }

    /// The same answer from an API that predates refused files.
    fn sync_answer_from_older_api() -> Value {
        json!({
            "project_id": "00000000-0000-0000-0000-000000000001",
            "files_received": 3,
            "files_indexed": 3,
            "errors": 0,
            "status": "completed",
            "committed": true
        })
    }

    #[test]
    fn a_synchronous_answer_names_its_refused_files_in_plain_words() {
        let rejections = parse_rejections(&sync_answer_with_rejections());
        assert_eq!(rejections.count, 1);
        assert_eq!(
            rejections.named,
            vec![RejectedFile {
                path: "src/generated/table.rs".into(),
                reason: "a value is too long for a 50-character field".into(),
            }]
        );
        assert_eq!(rejections.unnamed(), 0);
    }

    #[test]
    fn an_older_answer_reports_no_refusals() {
        assert!(parse_rejections(&sync_answer_from_older_api()).is_empty());
        assert!(parse_rejections(&json!({"status": "completed"})).is_empty());
        assert!(parse_rejections(&json!(null)).is_empty());
    }

    #[test]
    fn a_job_outcome_names_paths_from_results_and_counts_the_rest() {
        let progress = json!({
            "status": "completed",
            "results": {
                "files_indexed": 4,
                "files_failed": 0,
                "files_rejected": 3,
                "files_rejected_limits": [
                    {"sqlstate": "22001", "limit": {"type": "character varying", "length": 64, "column": "git_branch"}, "files": 3}
                ],
                "paths": {
                    "changed": ["docs/a.md"],
                    "unchanged": [],
                    "skipped_newer_version": [],
                    "deleted": [],
                    "rejected": ["data/one.json", "data/two.json"],
                    "rejected_reasons": [
                        {"path": "data/one.json", "sqlstate": "22001", "limit": {"type": "character varying", "length": 64, "column": "git_branch"}},
                        {"path": "data/two.json", "sqlstate": "XX000", "limit": null}
                    ],
                    "truncated": false
                }
            }
        });
        let rejections = parse_rejections(&progress);
        assert_eq!(rejections.count, 3);
        assert_eq!(rejections.unnamed(), 1);
        assert_eq!(
            rejections.named,
            vec![
                RejectedFile {
                    path: "data/one.json".into(),
                    reason: "a value is too long for a 64-character field".into(),
                },
                RejectedFile {
                    path: "data/two.json".into(),
                    reason: GENERIC_REJECTION_REASON.into(),
                },
            ]
        );
        assert_eq!(
            rejections.unnamed_reasons,
            vec![(
                "a value is too long for a 64-character field".to_string(),
                3
            )]
        );
    }

    #[test]
    fn a_job_outcome_without_paths_is_a_count_with_reasons() {
        let progress = json!({
            "status": "completed",
            "files_rejected": 2,
            "files_rejected_limits": [{"sqlstate": "22021", "limit": {"encoding": "UTF8"}, "files": 2}]
        });
        let rejections = parse_rejections(&progress);
        assert_eq!(rejections.count, 2);
        assert!(rejections.named.is_empty());
        assert_eq!(
            rejected_files_note(
                &rejections.named,
                rejections.unnamed(),
                &rejections.unnamed_reasons
            )
            .as_deref(),
            Some(
                "2 files could not be indexed, so searches do not cover them; the server did not say which ones (it holds bytes that are not valid UTF8 text). They are sent again when they change."
            )
        );
    }

    #[test]
    fn reasons_read_as_plain_words() {
        let words =
            |sqlstate: Option<&str>, limit: Value| reason_in_plain_words(sqlstate, Some(&limit));
        assert_eq!(
            words(
                Some("22001"),
                json!({"type": "character varying", "length": 50, "column": "language"})
            ),
            "a value is too long for a 50-character field"
        );
        assert_eq!(
            words(Some("22001"), json!(null)),
            "a value is too long for its field"
        );
        assert_eq!(
            words(Some("22021"), json!({"encoding": "UTF8"})),
            "it holds bytes that are not valid UTF8 text"
        );
        assert_eq!(
            words(Some("22021"), json!({"encoding": "not an encoding name!"})),
            "it holds bytes that are not valid text"
        );
        assert_eq!(
            words(
                Some("54000"),
                json!({"index": "some_index", "size": 9000, "max": 8191})
            ),
            "an entry is too large to index (9000 bytes, the most is 8191)"
        );
        assert_eq!(
            words(Some("23514"), json!({"constraint": "some_check"})),
            "a value is outside what the index accepts"
        );
        assert_eq!(
            words(Some("23502"), json!({"column": "path"})),
            "a required value is missing"
        );
        assert_eq!(words(Some("XX000"), json!(null)), GENERIC_REJECTION_REASON);
        assert_eq!(reason_in_plain_words(None, None), GENERIC_REJECTION_REASON);
    }

    #[test]
    fn the_note_names_a_bounded_list() {
        assert_eq!(rejected_files_note(&[], 0, &[]), None);
        let one = [RejectedFile {
            path: "src/a.rs".into(),
            reason: "a value is too long for a 50-character field".into(),
        }];
        assert_eq!(
            rejected_files_note(&one, 0, &[]).as_deref(),
            Some(
                "1 file could not be indexed, so searches do not cover it: src/a.rs (a value is too long for a 50-character field). It is sent again when it changes."
            )
        );
        let many: Vec<RejectedFile> = (0..12)
            .map(|index| RejectedFile {
                path: format!("f{index}.txt"),
                reason: GENERIC_REJECTION_REASON.into(),
            })
            .collect();
        let note = rejected_files_note(&many, 2, &[]).unwrap();
        assert!(note.starts_with("14 files could not be indexed"));
        assert!(note.contains("f9.txt (the server could not store this file)"));
        assert!(!note.contains("f10.txt"));
        assert!(note.ends_with(
            " and 2 more; the server did not name 2 others. They are sent again when they change."
        ));
    }

    #[test]
    fn fields_are_added_only_for_refusals() {
        let mut result = json!({"status": "success"});
        add_rejected_fields(&mut result, &[], 0, &[]);
        assert_eq!(result, json!({"status": "success"}));
        let files: Vec<RejectedFile> = (0..15)
            .map(|index| RejectedFile {
                path: format!("f{index}.txt"),
                reason: GENERIC_REJECTION_REASON.into(),
            })
            .collect();
        add_rejected_fields(&mut result, &files, 0, &[]);
        assert_eq!(result["files_rejected"], 15);
        assert!(result.get("files_rejected_unnamed").is_none());
        assert_eq!(
            result["files_rejected_examples"].as_array().unwrap().len(),
            REJECTED_EXAMPLES_MAX
        );
        assert!(result["files_rejected_note"]
            .as_str()
            .unwrap()
            .contains("and 5 more"));
    }

    #[test]
    fn rejections_of_several_answers_add_up() {
        let mut total = parse_rejections(&sync_answer_with_rejections());
        total.extend(parse_rejections(&json!({
            "files_rejected": 2,
            "files_rejected_paths": ["src/generated/table.rs", "b.txt"]
        })));
        total.extend(parse_rejections(&json!({"files_rejected": 1})));
        assert_eq!(total.named.len(), 2);
        assert_eq!(total.count, 3);
        assert_eq!(total.unnamed(), 1);
        let mut sent = parse_rejections(&json!({
            "files_rejected": 2,
            "files_rejected_paths": ["mine.txt", "not-sent.txt"]
        }));
        sent.retain_sent(&["mine.txt".to_string()]);
        assert_eq!(sent.named.len(), 1);
        assert_eq!(sent.count, 2);
    }

    #[test]
    fn unnamed_refusals_are_counted_and_said_to_be_unnamed() {
        let mut result = json!({"status": "success"});
        add_rejected_fields(
            &mut result,
            &[],
            3,
            &[(
                "a value is too long for a 64-character field".to_string(),
                3,
            )],
        );
        assert_eq!(result["files_rejected"], 3);
        assert_eq!(result["files_rejected_unnamed"], 3);
        assert_eq!(result["files_rejected_examples"], json!([]));
        assert_eq!(
            result["files_rejected_note"],
            "3 files could not be indexed, so searches do not cover them; the server did not say which ones (a value is too long for a 64-character field). They are sent again when they change."
        );
    }

    #[test]
    fn repeated_reasons_in_a_limits_list_add_up() {
        let answer = json!({
            "files_rejected": 5,
            "files_rejected_limits": [
                {"sqlstate": "22001", "limit": {"type": "character varying", "length": 64, "column": "git_branch"}, "files": 2},
                {"sqlstate": "22001", "limit": {"type": "character varying", "length": 64, "column": "machine_id"}, "files": 3}
            ],
            "results": {
                "files_rejected": 5,
                "files_rejected_limits": [
                    {"sqlstate": "22001", "limit": {"type": "character varying", "length": 64, "column": "git_branch"}, "files": 5}
                ]
            }
        });
        let rejections = parse_rejections(&answer);
        assert_eq!(rejections.count, 5);
        assert_eq!(
            rejections.unnamed_reasons,
            vec![(
                "a value is too long for a 64-character field".to_string(),
                5
            )]
        );
    }
}
