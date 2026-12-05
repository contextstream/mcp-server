//! No log line may hold the text someone searched with or asked. `log_mcp_request` wrote every search and media
//! query at debug (`[MCP_REQUEST] ... query="<the query>"`), which a hosted server would keep if its log level were
//! raised.
//!
//! A source check of every crate under `crates/` (their `src/`, outside test code, `src/bin/` and examples): no log
//! macro (`trace!` to `error!`, `event!`, `span!` and the `*_span!` macros) and no `#[instrument]` takes a value from
//! a query: a name in [`QUERY_NAMES`] (`input.query`, `raw_query`, `params.q`, `{query}` in a message, ...) or a
//! `query.text`, nor a key made from one: a name in [`QUERY_KEY_NAMES`] (`cache_key`, `scope_hash`, ...) or a
//! digest of a query (`digest(&req.query)`). A hash of a query and the fields beside it can be guessed back. Its
//! length (`.chars().count()`, `.len()`) and whether there is one (`.is_some()`, `.is_empty()`) may be logged. It
//! reads where a value comes from, so `query.workspace_id` is not a query and `query_chars = query.chars().count()` is
//! allowed. Text a person wrote is kept out of logs at debug and trace too: someone may raise the level while looking
//! into a problem.
//!
//! The second check: no `info!`, `warn!` or `error!` takes a local path, a name in [`PATH_NAMES`]
//! (`folder_path`, `path_for_log`, `{path}` in a message, ...) or any `.display()`. Its length
//! (`.chars().count()`, `.len()`, `.as_os_str().len()`) and its file name (`.file_name()`) may be
//! logged. A path may still be logged at debug.

use std::path::{Path, PathBuf};

/// Names whose value is text a customer searched with or asked.
const QUERY_NAMES: &[&str] = &[
    "query",
    "q",
    "raw_query",
    "query_text",
    "search_query",
    "user_query",
    "retrieval_query",
    "primary_query",
    "anchor_query",
    "auth_query",
    "trace_query",
    "code_syntax_query",
    "remaining_query",
    "question",
    "needle",
    "user_message",
];

/// Names whose value is a key made from a query: a cache's key and the warm cache's scope hash
/// hold a hash of the query with fields that can be guessed.
const QUERY_KEY_NAMES: &[&str] = &[
    "cache_key",
    "scope_hash",
    "query_hash",
    "query_digest",
    "query_sha256",
    "query_key",
];

/// A name whose value is a query or a key made from one.
fn from_query(name: &str) -> bool {
    QUERY_NAMES.contains(&name) || QUERY_KEY_NAMES.contains(&name)
}

const LOG_MACROS: &[&str] = &[
    "trace",
    "debug",
    "info",
    "warn",
    "error",
    "event",
    "span",
    "trace_span",
    "debug_span",
    "info_span",
    "warn_span",
    "error_span",
];

/// The `.rs` files under each crate's `src/`, outside `src/bin/`, examples and test files.
fn production_sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if path.is_dir() {
                if !matches!(name, "bin" | "examples" | "tests" | "benches" | "fixtures") {
                    walk(&path, out);
                }
            } else if name.ends_with(".rs")
                && !name.ends_with("_tests.rs")
                && !name.ends_with("_test.rs")
                && name != "tests.rs"
                && name != "test_support.rs"
            {
                out.push(path);
            }
        }
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("read crates/").flatten() {
        if entry.file_name() != "vendor" {
            walk(&entry.path().join("src"), &mut out);
        }
    }
    out.sort();
    out
}

/// The byte just past the bracket that closes the one at `open` (`(` or `{`), skipping comments, strings (raw ones
/// too) and char literals.
fn closing(text: &[u8], open: usize) -> usize {
    let (opening, closing) = (text[open], if text[open] == b'(' { b')' } else { b'}' });
    let (mut depth, mut i) = (0usize, open);
    while i < text.len() {
        let ident_before = i > 0 && (text[i - 1].is_ascii_alphanumeric() || text[i - 1] == b'_');
        if text[i] == b'r' && !ident_before {
            let hashes = text[i + 1..]
                .iter()
                .take_while(|&&byte| byte == b'#')
                .count();
            if text.get(i + 1 + hashes) == Some(&b'"') {
                let mut end = vec![b'"'];
                end.extend(std::iter::repeat_n(b'#', hashes));
                let body = i + 2 + hashes;
                i = text[body..]
                    .windows(end.len())
                    .position(|window| window == end.as_slice())
                    .map_or(text.len(), |at| body + at + end.len());
                continue;
            }
        }
        match text[i] {
            b'/' if text.get(i + 1) == Some(&b'/') => {
                while i < text.len() && text[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if text.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < text.len() && !(text[i] == b'*' && text[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b'"' => {
                i += 1;
                while i < text.len() && text[i] != b'"' {
                    i += if text[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'\'' if i + 2 < text.len() && text[i + 2] == b'\'' => i += 2,
            b'\'' if i + 3 < text.len() && text[i + 1] == b'\\' && text[i + 3] == b'\'' => i += 3,
            byte if byte == opening => depth += 1,
            byte if byte == closing => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    text.len()
}

/// The byte ranges of `#[cfg(test)]` items with a body.
fn test_regions(text: &str) -> Vec<(usize, usize)> {
    static ITEM: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let item = ITEM.get_or_init(|| {
        regex::Regex::new(
            r"^(?:\s*#\[[^\]]*\])*\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:mod|fn|impl)\b",
        )
        .unwrap()
    });
    let bytes = text.as_bytes();
    let mut regions = Vec::new();
    for (at, _) in text.match_indices("#[cfg(test)]") {
        let rest = &text[at + "#[cfg(test)]".len()..];
        if !item.is_match(rest) {
            continue;
        }
        let (Some(brace), semicolon) = (rest.find('{'), rest.find(';')) else {
            continue;
        };
        if semicolon.is_some_and(|semicolon| semicolon < brace) {
            continue;
        }
        let open = at + "#[cfg(test)]".len() + brace;
        regions.push((at, closing(bytes, open)));
    }
    regions
}

/// Each query value `arguments` (a log macro's or `#[instrument(fields(..))]`'s) takes.
fn query_values(arguments: &str) -> Vec<String> {
    use std::sync::OnceLock;
    static PATTERNS: OnceLock<[regex::Regex; 5]> = OnceLock::new();
    let [literal, field_name, length, path, inline] = PATTERNS.get_or_init(|| {
        [
            regex::Regex::new(r#"(?s)"(?:[^"\\]|\\.)*""#).unwrap(),
            regex::Regex::new(r"\b[A-Za-z_][A-Za-z0-9_.]*\s*=([^=]|$)").unwrap(),
            regex::Regex::new(
                r"(?:[A-Za-z_][A-Za-z0-9_.]*(?:\.(?:as_str|as_deref|trim)\(\))*\.(?:len|is_empty|is_some|is_none)\(\))|(?:[A-Za-z_][A-Za-z0-9_.]*(?:\.(?:as_str|as_deref|trim)\(\))*\.chars\(\)\.count\(\))",
            )
            .unwrap(),
            regex::Regex::new(
                r"[A-Za-z_][A-Za-z0-9_]*(?:\s*\.\s*[A-Za-z_][A-Za-z0-9_]*(?:\(\))?)*",
            )
            .unwrap(),
            regex::Regex::new(r"\{([A-Za-z_][A-Za-z0-9_]*)(?::[^}]*)?\}").unwrap(),
        ]
    });
    let mut found = Vec::new();
    for message in literal.find_iter(arguments) {
        for capture in inline.captures_iter(message.as_str()) {
            if from_query(&capture[1]) {
                found.push(format!("{{{}}}", &capture[1]));
            }
        }
    }
    let code = literal.replace_all(arguments, "\"\"");
    let code = field_name.replace_all(&code, "$1");
    let code = length.replace_all(&code, "0");
    for value in path.find_iter(&code) {
        let before = code[..value.start()].trim_end();
        let after = code[value.end()..].trim_start();
        if after.starts_with('!') || after.starts_with("::") || before.ends_with("::") {
            continue;
        }
        let mut segments: Vec<String> = value
            .as_str()
            .split('.')
            .map(|segment| segment.split_whitespace().collect())
            .collect();
        if after.starts_with('(') {
            // `x.method(` is a call on `x`; a bare `function(` is no value.
            segments.pop();
        }
        let field = segments
            .iter()
            .rev()
            .find(|segment| !segment.ends_with("()"));
        let query_text = segments.len() >= 2
            && segments[segments.len() - 2] == "query"
            && segments[segments.len() - 1] == "text";
        if query_text || field.is_some_and(|field| from_query(field)) {
            found.push(value.as_str().split_whitespace().collect());
        }
    }
    found
}

/// Every log macro call and `#[instrument]` outside test code in `text` that takes a query's value, as
/// `line: what`.
fn query_text_logged(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let tests = test_regions(text);
    let in_test = |at: usize| {
        tests
            .iter()
            .any(|(start, end)| (*start..*end).contains(&at))
    };
    let line_of = |at: usize| text[..at].matches('\n').count() + 1;
    let mut found = Vec::new();
    for (bang, _) in text.match_indices("!(") {
        let start = text[..bang]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |at| at + 1);
        let name = &text[start..bang];
        if !LOG_MACROS.contains(&name) || in_test(bang) {
            continue;
        }
        let close = closing(bytes, bang + 1);
        let arguments = &text[bang + 2..close.saturating_sub(1)];
        // `event!(target: "...", Level::INFO, ...)`: the level follows the target.
        let leveled = arguments.trim_start();
        let leveled = match leveled.strip_prefix("target:") {
            Some(rest) => rest.split_once(',').map_or(rest, |(_, after)| after),
            None => leveled,
        };
        let leveled = leveled.trim_start().trim_start_matches("tracing::");
        if matches!(name, "event" | "span") && !leveled.starts_with("Level::") {
            continue;
        }
        for value in query_values(arguments) {
            found.push(format!("{}: {name}! takes {value}", line_of(bang)));
        }
    }
    for (at, _) in text.match_indices("instrument]") {
        let attribute = text[..at].trim_end_matches("tracing::");
        if attribute.ends_with("#[") && !in_test(at) {
            found.push(format!(
                "{}: #[instrument] records every argument",
                line_of(at)
            ));
        }
    }
    for (at, _) in text.match_indices("instrument(") {
        let attribute = text[..at].trim_end_matches("tracing::");
        if !attribute.ends_with("#[") || in_test(at) {
            continue;
        }
        let open = at + "instrument".len();
        let close = closing(bytes, open);
        if close <= open + 1 {
            continue;
        }
        let arguments = &text[open + 1..close - 1];
        let mut skipped: Vec<&str> = Vec::new();
        let skip_all = arguments.contains("skip_all");
        if let Some(skip) = arguments.find("skip(") {
            let end = closing(arguments.as_bytes(), skip + 4);
            skipped = arguments[skip + 5..end - 1]
                .split(',')
                .map(str::trim)
                .collect();
        }
        if let Some(fields) = arguments.find("fields(") {
            let end = closing(arguments.as_bytes(), fields + 6);
            for value in query_values(&arguments[fields + 7..end - 1]) {
                found.push(format!("{}: #[instrument] records {value}", line_of(at)));
            }
        }
        let Some(function) = text[close..].find("fn ").map(|offset| close + offset) else {
            continue;
        };
        let Some(open) = text[function..].find('(').map(|offset| function + offset) else {
            continue;
        };
        let parameters = &text[open + 1..closing(bytes, open) - 1];
        for parameter in parameters.split(',') {
            let Some((name, _)) = parameter.split_once(':') else {
                continue;
            };
            let name = name.trim().trim_start_matches("mut ").trim();
            // `Query(params): Query<P>` records `params`.
            let name = name.split_once('(').map_or(name, |(_, inner)| {
                inner
                    .trim_end_matches(')')
                    .trim_start_matches("mut ")
                    .trim()
            });
            if !skip_all && !skipped.contains(&name) && from_query(name) {
                found.push(format!(
                    "{}: #[instrument] records the argument {name}",
                    line_of(at)
                ));
            }
        }
    }
    found
}

/// Names whose value is a local file or folder path.
const PATH_NAMES: &[&str] = &[
    "path",
    "folder_path",
    "folder",
    "root",
    "path_for_log",
    "cwd",
    "checkout_root",
    "local_root",
];

/// The log macros that write at info or above.
const INFO_OR_ABOVE: &[&str] = &["info", "warn", "error"];

/// Each path value `arguments` (an `info!`, `warn!` or `error!` call's) takes.
fn path_values(arguments: &str) -> Vec<String> {
    use std::sync::OnceLock;
    static PATTERNS: OnceLock<[regex::Regex; 5]> = OnceLock::new();
    let [literal, field_name, length, path, inline] = PATTERNS.get_or_init(|| {
        [
            regex::Regex::new(r#"(?s)"(?:[^"\\]|\\.)*""#).unwrap(),
            regex::Regex::new(r"\b[A-Za-z_][A-Za-z0-9_.]*\s*=([^=]|$)").unwrap(),
            regex::Regex::new(
                r"(?:[A-Za-z_][A-Za-z0-9_.]*\.as_os_str\(\)\.len\(\))|(?:[A-Za-z_][A-Za-z0-9_.]*\.file_name\(\)(?:\.[a-z_]+\(\))*)|(?:[A-Za-z_][A-Za-z0-9_.]*(?:\.(?:as_str|as_deref|trim)\(\))*\.(?:len|is_empty|is_some|is_none)\(\))|(?:[A-Za-z_][A-Za-z0-9_.]*(?:\.(?:as_str|as_deref|trim)\(\))*\.chars\(\)\.count\(\))",
            )
            .unwrap(),
            regex::Regex::new(
                r"[A-Za-z_][A-Za-z0-9_]*(?:\s*\.\s*[A-Za-z_][A-Za-z0-9_]*(?:\(\))?)*",
            )
            .unwrap(),
            regex::Regex::new(r"\{([A-Za-z_][A-Za-z0-9_]*)(?::[^}]*)?\}").unwrap(),
        ]
    });
    let mut found = Vec::new();
    for message in literal.find_iter(arguments) {
        for capture in inline.captures_iter(message.as_str()) {
            if PATH_NAMES.contains(&&capture[1]) {
                found.push(format!("{{{}}}", &capture[1]));
            }
        }
    }
    let code = literal.replace_all(arguments, "\"\"");
    let code = field_name.replace_all(&code, "$1");
    let code = length.replace_all(&code, "0");
    for value in path.find_iter(&code) {
        let before = code[..value.start()].trim_end();
        let after = code[value.end()..].trim_start();
        if after.starts_with('!') || after.starts_with("::") || before.ends_with("::") {
            continue;
        }
        let mut segments: Vec<String> = value
            .as_str()
            .split('.')
            .map(|segment| segment.split_whitespace().collect())
            .collect();
        if after.starts_with('(') {
            segments.pop();
        }
        let shown = segments.iter().any(|segment| segment == "display()");
        let field = segments
            .iter()
            .rev()
            .find(|segment| !segment.ends_with("()"));
        if shown || field.is_some_and(|field| PATH_NAMES.contains(&field.as_str())) {
            found.push(value.as_str().split_whitespace().collect());
        }
    }
    found
}

/// Every `info!`, `warn!` or `error!` outside test code in `text` that takes a local path, as
/// `line: what`.
fn paths_logged(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let tests = test_regions(text);
    let in_test = |at: usize| {
        tests
            .iter()
            .any(|(start, end)| (*start..*end).contains(&at))
    };
    let line_of = |at: usize| text[..at].matches('\n').count() + 1;
    let mut found = Vec::new();
    for (bang, _) in text.match_indices("!(") {
        let start = text[..bang]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |at| at + 1);
        let name = &text[start..bang];
        if !INFO_OR_ABOVE.contains(&name) || in_test(bang) {
            continue;
        }
        let close = closing(bytes, bang + 1);
        let arguments = &text[bang + 2..close.saturating_sub(1)];
        for value in path_values(arguments) {
            found.push(format!("{}: {name}! takes {value}", line_of(bang)));
        }
    }
    found
}

#[test]
fn no_crate_logs_a_local_path_at_info_or_above() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut leaks = Vec::new();
    for path in &production_sources() {
        let text = std::fs::read_to_string(path).expect("a source file");
        let shown = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .display()
            .to_string();
        leaks.extend(
            paths_logged(&text)
                .into_iter()
                .map(|leak| format!("{shown}:{leak}")),
        );
    }
    assert!(
        leaks.is_empty(),
        "{} log line(s) at info or above take a local path; log its length \
         (`path_chars = path.chars().count()`) or its file name instead:\n{}",
        leaks.len(),
        leaks.join("\n")
    );
}

/// The path check itself: what it finds and what it lets through.
#[test]
fn the_check_finds_a_logged_path_and_lets_its_length_through() {
    let leaks = paths_logged;
    assert_eq!(
        leaks(r#"warn!("auto-index failed for {}: {}", path_for_log, e);"#).len(),
        1
    );
    assert_eq!(leaks(r#"info!(path = %folder_path, "done");"#).len(), 1);
    assert_eq!(
        leaks(r#"warn!("{} has comments", settings.display());"#).len(),
        1
    );
    assert_eq!(leaks(r#"error!("failed in {root}");"#).len(), 1);
    assert!(leaks(r#"info!(path_chars = folder_path.chars().count(), "done");"#).is_empty());
    assert!(leaks(r#"info!(path_chars = binary.as_os_str().len(), "exec");"#).is_empty());
    assert!(leaks(
        r#"warn!(file = %path.file_name().unwrap_or_default().to_string_lossy(), "x");"#
    )
    .is_empty());
    assert!(leaks(r#"debug!("watching {}", folder);"#).is_empty());
    assert!(leaks(r#"warn!("hooks for {}: {}", editor.display_name(), e);"#).is_empty());
    // A path under other names and through other methods (the review's shapes), and in an
    // `event!` or a span at info or above.
    assert_eq!(leaks(r#"warn!(d = %dir.to_string_lossy());"#).len(), 1);
    assert_eq!(leaks(r#"error!("{:?}", file_path);"#).len(), 1);
    assert_eq!(leaks(r#"warn!("{}", x.p().to_string_lossy());"#).len(), 1);
    assert_eq!(leaks(r#"warn!("x {}", local_root_abs);"#).len(), 1);
    assert_eq!(leaks(r#"warn!("{}", h.join("x").display());"#).len(), 1);
    assert_eq!(leaks(r#"event!(Level::WARN, "{}", folder);"#).len(), 1);
    assert_eq!(leaks(r#"info_span!("s", r = %checkout_root);"#).len(), 1);
    assert_eq!(leaks(r#"event!(Level::DEBUG, "{}", folder);"#).len(), 0);
    let name_only = r#"warn!(f = %e.path().file_name().unwrap().to_string_lossy());"#;
    assert_eq!(leaks(name_only).len(), 0);
    // A name a `let` binds to a path, in that `let`'s block.
    let bound = |line: &str| {
        let source = format!("fn f() {{\n    {line}\n    info!(\"x {{}}\", v);\n}}\n");
        leaks(&source).len()
    };
    assert_eq!(bound("let v = Path::new(raw);"), 1);
    assert_eq!(bound("let v = folder_path.to_string();"), 1);
    assert_eq!(bound("let v = home.join(\"x\");"), 1);
    assert_eq!(bound("let v = folder_path.len();"), 0);
    assert_eq!(bound("let v = mark(&target.folder_path);"), 0);
}

#[test]
fn no_crate_logs_the_text_of_a_query() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut leaks = Vec::new();
    let sources = production_sources();
    assert!(
        sources.len() > 200,
        "the crates' sources: {}",
        sources.len()
    );
    for path in &sources {
        let text = std::fs::read_to_string(path).expect("a source file");
        let shown = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .display()
            .to_string();
        leaks.extend(
            query_text_logged(&text)
                .into_iter()
                .map(|leak| format!("{shown}:{leak}")),
        );
    }
    assert!(
        leaks.is_empty(),
        "{} log line(s) take a query's text or a key made from it; log its length (`query_chars = query.chars().count()`) and no key:\n{}",
        leaks.len(),
        leaks.join("\n")
    );
}

/// The check itself: what it finds and what it lets through.
#[test]
fn the_check_finds_a_querys_text_and_lets_its_length_through() {
    let leaks = query_text_logged;
    assert_eq!(
        leaks(r#"info!("Performing exhaustive search: {}", request.query);"#).len(),
        1
    );
    assert_eq!(
        leaks(r#"warn!(query = %request.query, error = %e, "scan failed");"#).len(),
        1
    );
    assert_eq!(
        leaks(r#"info!("Searching {}: {}", workspace_id, params.q);"#).len(),
        1
    );
    assert_eq!(
        leaks(r#"debug!("rewrote '{}' -> '{}'", raw_query, retrieval_query);"#).len(),
        2
    );
    assert_eq!(
        leaks(r#"info!("hybrid search for: {}", query.text);"#).len(),
        1
    );
    assert_eq!(leaks(r#"info!("asked {question}");"#).len(), 1);
    assert_eq!(
        leaks(r#"tracing::info_span!("s", q = %truncate(&req.query, 80));"#).len(),
        1
    );
    assert_eq!(
        leaks("#[instrument(skip(self, pool))]\nasync fn search(&self, pool: &PgPool, query: &str) {}").len(),
        1
    );
    assert_eq!(
        leaks("#[instrument(skip(self), fields(query_text = %query.text))]\nfn route(&self) {}")
            .len(),
        1
    );
    assert!(
        leaks(r#"info!(mode = "exhaustive", query_chars = request.query.chars().count());"#)
            .is_empty()
    );
    assert!(
        leaks(r#"info!(query_len = request.query.len(), has_q = params.q.is_some(), "x");"#)
            .is_empty()
    );
    assert!(leaks(r#"info!("Listing todos - workspace: {:?}", query.workspace_id);"#).is_empty());
    assert!(leaks(r#"info!("Analyzing query performance");"#).is_empty());
    assert_eq!(
        leaks(r#"info!("q: {}", request.query.trim_matches(' '));"#).len(),
        1
    );
    // A key made from a query: a digest of it, a cache key, a scope hash.
    assert_eq!(leaks(r#"debug!(d = %digest(&req.query), "x");"#).len(), 1);
    assert_eq!(leaks(r#"debug!("hit: key={}", cache_key);"#).len(), 1);
    assert_eq!(leaks(r#"debug!("hit: {cache_key}");"#).len(), 1);
    assert_eq!(leaks(r#"debug!(h = %s.scope_hash, "x");"#).len(), 1);
    assert!(leaks(r#"debug!(kind = k, "wrote");"#).is_empty());
    assert!(leaks(r#"debug!("cache hit");"#).is_empty());
    assert!(
        leaks("#[cfg(test)]\n    marks: bool,\n}\nfn f() { info!(\"{}\", request.query); }\n")
            .len()
            == 1
    );
    assert!(
        leaks("#[instrument(skip(self, query))]\nasync fn search(&self, query: &str) {}")
            .is_empty()
    );
    assert!(leaks("#[instrument(skip_all)]\nasync fn search(query: &str) {}").is_empty());
    assert_eq!(
        leaks("#[tracing::instrument]\nasync fn search(query: &str) {}").len(),
        1
    );
    // A raw string's quotes and braces close nothing.
    assert_eq!(
        leaks("#[cfg(test)]\nmod t {\n    const X: &str = r#\"{\"x\"#;\n}\nfn f() { info!(\"{}\", req.query); }\n")
            .len(),
        1
    );
    assert!(
        leaks("#[cfg(test)]\nmod tests {\n    fn f() { info!(\"{}\", request.query); }\n}\n")
            .is_empty()
    );
    // A target comes before the level.
    assert_eq!(
        leaks(r#"tracing::event!(target: "t", Level::INFO, "q {}", request.query);"#).len(),
        1
    );
    // The rollout log this crate wrote before.
    assert_eq!(
        leaks("debug!(\n    \"tool={} query=\\\"{}\\\"\",\n    tool,\n    query,\n);").len(),
        1
    );
    assert!(leaks(r#"debug!("tool={} chars={}", tool, query.chars().count());"#).is_empty());
    // The client's request logger, as it was: an API request's URL, which carries a GET's query
    // string, and its body.
    assert_eq!(leaks(r#"debug!("{} body: {}", url, body_json);"#).len(), 2);
    assert_eq!(leaks(r#"debug!("{} (no body)", url);"#).len(), 1);
    assert_eq!(leaks(r#"debug!("{} (review)", api_path);"#).len(), 1);
    assert_eq!(leaks(r#"debug!("{} body: {} bytes", route, n);"#).len(), 0);
    // A key under its usual names; a question's fixed key is not one.
    assert_eq!(leaks(r#"debug!("hit: key={}", key);"#).len(), 1);
    assert_eq!(leaks(r#"debug!(k = %scope.hash, "x");"#).len(), 1);
    assert_eq!(leaks(r#"debug!("{}", fingerprint);"#).len(), 1);
    assert_eq!(leaks(r#"debug!(%reason, key = question.key, "x");"#).len(), 0);
    // A name a `let` binds to a query's value, or to a key made from one, in that `let`'s block.
    let bound = |line: &str| {
        let source = format!("fn f() {{\n    {line}\n    debug!(\"x {{}}\", v);\n}}\n");
        leaks(&source).len()
    };
    assert_eq!(bound("let v = &cache_key;"), 1);
    assert_eq!(bound("let v = input.query.clone();"), 1);
    assert_eq!(bound("let v = sha256_hex(&input.query);"), 1);
    assert_eq!(bound("let v = scope_hash_for_recall(ws);"), 1);
    assert_eq!(bound("let v = format!(\"{}:{}\", ws, query);"), 1);
    assert_eq!(bound("let v = input.query.chars().count();"), 0);
    assert_eq!(bound("let v = workspace_id.to_string();"), 0);
    let outside = "fn f() {\n {\n let v = query.clone();\n }\n debug!(\"x {}\", v);\n}\n";
    assert_eq!(leaks(outside).len(), 0);
}
