//! Callers from the code graph for a shell search of a function name.
//!
//! When an agent runs `grep`, `rg` or `git grep` for what looks like a
//! function name, it is usually asking who calls it. The search itself always
//! runs, unchanged, on the files as they are on disk, so its lines are exactly
//! grep's. This adds what grep cannot say: the functions the project's code
//! graph has as callers of that name, as context beside the search.
//!
//! Off by default: `CONTEXTSTREAM_GREP_CALLERS=on` turns it on. Once per name
//! per session, with a short deadline; a miss or a slow answer adds nothing.

use std::time::Duration;

use futures::future::join_all;
use serde_json::Value;

use super::common::ApiConfig;

/// The switch: `on`, `1`, `true` or `yes`.
pub(crate) const ENV_SWITCH: &str = "CONTEXTSTREAM_GREP_CALLERS";
const FETCH_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_NAMES: usize = 3;
const MAX_CALLERS_SHOWN: usize = 8;

pub(crate) fn is_enabled() -> bool {
    std::env::var(ENV_SWITCH).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Split a shell line into words, honouring single and double quotes. Command
/// separators (`;`, `&&`, `||`, `|`) outside quotes come back as words of
/// their own. Enough for reading a search's pattern; not a shell.
fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    word.push(q);
                }
            }
            '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        // Inside double quotes the shell keeps a backslash
                        // before anything but these.
                        '\\' if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                            word.push(chars.next().unwrap_or('\\'));
                        }
                        _ => word.push(q),
                    }
                }
            }
            ';' | '|' | '&' | '\n' => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
                let mut separator = c.to_string();
                if matches!(c, '|' | '&') && chars.peek() == Some(&c) {
                    separator.push(chars.next().unwrap_or(c));
                }
                words.push(separator);
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\\' => {
                in_word = true;
                // Outside quotes a backslash keeps the next character.
                word.push('\\');
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            _ => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

fn is_separator(word: &str) -> bool {
    matches!(word, ";" | "|" | "||" | "&" | "&&" | "\n")
}

/// The pattern of one search command (its words, the program first): the
/// value of `-e`/`--regexp`, else the first word that is not an option or an
/// option's value.
fn search_pattern(words: &[String]) -> Option<&str> {
    let mut rest = words.iter().map(String::as_str);
    let program = rest.next()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    let mut rest: Vec<&str> = match program {
        "grep" | "egrep" | "fgrep" | "rg" => rest.collect(),
        "git" => {
            let words: Vec<&str> = rest.collect();
            let at = words.iter().position(|word| *word == "grep")?;
            words[at + 1..].to_vec()
        }
        _ => return None,
    }
    .into_iter()
    .rev()
    .collect();
    // Options that take a value as the next word.
    const WITH_VALUE: &[&str] = &[
        "-A",
        "-B",
        "-C",
        "-m",
        "-f",
        "-g",
        "-t",
        "-T",
        "--include",
        "--exclude",
        "--exclude-dir",
        "--glob",
        "--type",
        "--max-count",
        "--context",
        "--after-context",
        "--before-context",
    ];
    while let Some(word) = rest.pop() {
        if word == "-e" || word == "--regexp" {
            return rest.pop();
        }
        if let Some(value) = word.strip_prefix("--regexp=") {
            return Some(value);
        }
        if word == "--" {
            return rest.pop();
        }
        if WITH_VALUE.contains(&word) {
            rest.pop();
            continue;
        }
        if word.starts_with('-') && word.len() > 1 {
            continue;
        }
        return Some(word);
    }
    None
}

/// Whether a word reads as a function's name rather than an ordinary word: an
/// identifier of six characters or more with a case change inside or an
/// underscore (`CheckPullMergeable`, `is_merge_style_allowed`).
fn looks_like_function_name(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if word.len() < 6
        || !(first.is_ascii_alphabetic() || first == '_')
        || !word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return false;
    }
    let inner_underscore = word.trim_matches('_').contains('_');
    let case_change = word
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase());
    inner_underscore || case_change
}

/// The function names a shell line searches for: from each `grep`, `rg` or
/// `git grep` in it, the alternatives of its pattern that read as function
/// names, with what a pattern puts around a name (`func `, `\b`, `(`) taken
/// off. At most three, in order, each once.
pub(crate) fn function_names_in_search(command: &str) -> Vec<String> {
    let words = shell_words(command);
    let mut names: Vec<String> = Vec::new();
    for segment in words.split(|word| is_separator(word)) {
        let Some(pattern) = search_pattern(segment) else {
            continue;
        };
        for alternative in pattern.split("\\|").flat_map(|part| part.split('|')) {
            let alternative = alternative.replace("\\b", " ").replace("\\s*", " ");
            // The name is the last identifier of the alternative: `func Name(`,
            // `pull_service\.Name(`, `^def name`.
            let Some(name) = alternative
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .rfind(|part| !part.is_empty())
            else {
                continue;
            };
            if looks_like_function_name(name) && !names.iter().any(|seen| seen == name) {
                names.push(name.to_string());
                if names.len() == MAX_NAMES {
                    return names;
                }
            }
        }
    }
    names
}

/// One caller the graph has for a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Caller {
    pub file_path: String,
    pub name: String,
}

/// The callers in a `/graph/usages` answer: its `CALLS` rows, each file and
/// name once.
pub(crate) fn callers_in_answer(answer: &Value) -> Vec<Caller> {
    let payload = answer
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(answer);
    let mut callers: Vec<Caller> = Vec::new();
    for row in payload
        .get("usages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
        if text("usage_type") != "CALLS" || text("file_path").is_empty() || text("name").is_empty()
        {
            continue;
        }
        let caller = Caller {
            file_path: text("file_path").to_string(),
            name: text("name").to_string(),
        };
        if !callers.contains(&caller) {
            callers.push(caller);
        }
    }
    callers
}

/// The note for the names that have callers, or `None` when none has.
pub(crate) fn format_note(found: &[(String, Vec<Caller>)]) -> Option<String> {
    let lines: Vec<String> = found
        .iter()
        .filter(|(_, callers)| !callers.is_empty())
        .map(|(name, callers)| {
            let shown: Vec<String> = callers
                .iter()
                .take(MAX_CALLERS_SHOWN)
                .map(|caller| format!("{} {}", caller.file_path, caller.name))
                .collect();
            let more = callers.len().saturating_sub(MAX_CALLERS_SHOWN);
            let more = if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            };
            format!("- {name} is called by: {}{more}", shown.join("; "))
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "[GRAPH_CALLERS] From the code graph (the committed index), for the names in this search; a function by this name in any file counts. The search runs unchanged.\n{}",
        lines.join("\n")
    ))
}

async fn fetch_callers(config: &ApiConfig, project_id: &str, name: &str) -> Vec<Caller> {
    let Ok(client) = mcp_client::http::client_builder()
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(Duration::from_millis(150))
        .build()
    else {
        return Vec::new();
    };
    let url = format!(
        "{}/api/v1/graph/usages",
        config.api_url.trim_end_matches('/')
    );
    let mut body = serde_json::json!({
        "target_id": name,
        "target_type": "function",
        "project_id": project_id,
    });
    if let Some(workspace_id) = config.workspace_id.as_deref().map(str::trim) {
        if !workspace_id.is_empty() {
            body["workspace_id"] = Value::String(workspace_id.to_string());
        }
    }
    let request = client
        .post(&url)
        .json(&body)
        .header("X-API-Key", config.api_key.trim());
    let Ok(Ok(response)) = tokio::time::timeout(FETCH_TIMEOUT, request.send()).await else {
        return Vec::new();
    };
    if !response.status().is_success() {
        return Vec::new();
    }
    match tokio::time::timeout(FETCH_TIMEOUT, response.json::<Value>()).await {
        Ok(Ok(answer)) => callers_in_answer(&answer),
        _ => Vec::new(),
    }
}

/// The callers note for a `Bash` call, when the setting is on, the project is
/// known and the command searches for function names not yet answered in this
/// session.
pub(crate) async fn note_for_bash(
    input: &Value,
    cwd: &str,
    command: &str,
    config: &ApiConfig,
) -> Option<String> {
    if !is_enabled() || !config.is_configured() {
        return None;
    }
    let project_id = config.project_id.as_deref().map(str::trim)?;
    if project_id.is_empty() {
        return None;
    }
    let names: Vec<String> = function_names_in_search(command)
        .into_iter()
        .filter(|name| {
            super::mid_run_notices::claim_once_per_session(
                input,
                cwd,
                &format!("grep_callers:{name}"),
            )
        })
        .collect();
    if names.is_empty() {
        return None;
    }
    let callers = join_all(
        names
            .iter()
            .map(|name| fetch_callers(config, project_id, name)),
    )
    .await;
    let found: Vec<(String, Vec<Caller>)> = names.into_iter().zip(callers).collect();
    format_note(&found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_come_from_each_search_in_the_line_and_only_when_they_read_as_functions() {
        // A plain search, with what a pattern puts around a name taken off.
        assert_eq!(
            function_names_in_search(
                r#"grep -rn "CheckPullMergeable(" --include=*.go . | grep -v "_test\|func ""#
            ),
            vec!["CheckPullMergeable"]
        );
        // Alternatives, a package prefix, an option that takes a value, and a
        // second search after a separator.
        assert_eq!(
            function_names_in_search(
                r#"grep -rn -A 3 "pull_service\.Merge(\|func doMergeAndPush\|IsMergeStyleAllowed" services routers; sed -n 1,20p a.go; rg -e 'is_merge_style_allowed' src"#
            ),
            vec![
                "doMergeAndPush",
                "IsMergeStyleAllowed",
                "is_merge_style_allowed"
            ]
        );
        assert_eq!(
            function_names_in_search(
                "cd repo && git grep -n 'handlePullRequestAutoMerge' -- '*.go'"
            ),
            vec!["handlePullRequestAutoMerge"]
        );
        // Ordinary words, short names, text with spaces and filters of
        // another command's output name no function.
        for command in [
            "grep -rn 'merge' services",
            "grep -n \"TODO\" file.go",
            "grep -rn 'require linear history' docs",
            "ps aux | grep contextstream",
            "ls services/pull | grep -i queue",
            "sed -n 1,40p services/pull/CheckPullMergeable.go",
            "echo CheckPullMergeable",
        ] {
            assert!(function_names_in_search(command).is_empty(), "{command}");
        }
        // At most three names.
        assert_eq!(
            function_names_in_search(
                "grep -rn 'AlphaBeta\\|GammaDelta\\|EpsilonZeta\\|EtaTheta' ."
            )
            .len(),
            3
        );
    }

    #[test]
    fn only_calls_count_as_callers_and_each_once() {
        let answer = json!({"data": {"usages": [
            {"id": "a.go::Run", "file_path": "a.go", "name": "Run", "usage_type": "CALLS"},
            {"id": "a.go::Run", "file_path": "a.go", "name": "Run", "usage_type": "CALLS"},
            {"id": "b.go::T", "file_path": "b.go", "name": "T", "usage_type": "USES_TYPE"},
            {"id": "c.go::Go", "file_path": "c.go", "name": "Go", "usage_type": "CALLS"},
        ]}});
        let callers = callers_in_answer(&answer);
        assert_eq!(
            callers,
            vec![
                Caller {
                    file_path: "a.go".into(),
                    name: "Run".into()
                },
                Caller {
                    file_path: "c.go".into(),
                    name: "Go".into()
                },
            ]
        );
        // The same answer without the API's envelope.
        assert_eq!(callers_in_answer(&answer["data"]), callers);
        assert!(callers_in_answer(&json!({"usages": []})).is_empty());
    }

    #[test]
    fn the_note_names_callers_and_says_nothing_when_there_are_none() {
        let caller = |n: usize| Caller {
            file_path: format!("pkg/f{n}.go"),
            name: format!("Caller{n}"),
        };
        let note = format_note(&[
            ("CheckMerge".to_string(), vec![caller(1), caller(2)]),
            ("NoCallers".to_string(), vec![]),
            ("ManyCallers".to_string(), (0..11).map(caller).collect()),
        ])
        .expect("a note");
        assert!(note.starts_with("[GRAPH_CALLERS] "));
        assert!(note.contains("The search runs unchanged."));
        assert!(note.contains("- CheckMerge is called by: pkg/f1.go Caller1; pkg/f2.go Caller2"));
        assert!(!note.contains("NoCallers"));
        assert!(note.contains("pkg/f7.go Caller7 (+3 more)"));
        assert_eq!(format_note(&[("NoCallers".to_string(), vec![])]), None);
        assert_eq!(format_note(&[]), None);
    }

    #[test]
    fn the_setting_is_off_by_default() {
        if std::env::var(ENV_SWITCH).is_err() {
            assert!(!is_enabled());
        }
    }
}
