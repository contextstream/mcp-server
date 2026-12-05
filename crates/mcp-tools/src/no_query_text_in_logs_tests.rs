//! No log line may hold the text someone searched with or asked. `log_mcp_request` wrote every search and media
//! query at debug (`[MCP_REQUEST] ... query="<the query>"`), which a hosted server would keep if its log level were
//! raised.
//!
//! A source check of every crate under `crates/` (their `src/`, outside test code, `src/bin/` and examples): no log
//! macro (`trace!` to `error!`, `event!`, `span!` and the `*_span!` macros) and no `#[instrument]` takes a value from
//! a query: a name in [`QUERY_NAMES`] (`input.query`, `raw_query`, `params.q`, `{query}` in a message, ...) or a
//! `query.text`; nor a key made from one: a name in [`QUERY_KEY_NAMES`] (`cache_key`, `scope_hash`, `key`, `hash`,
//! ...) or a digest of a query (`digest(&req.query)`), since a hash of a query and the fields beside it can be
//! guessed back; nor an API request's URL, path or body, a name in [`REQUEST_NAMES`] (`url`, `api_path`,
//! `body_json`, ...), since a GET's query string and a body carry the query; nor the API's error to a request,
//! which can repeat the query, other than its `.code()` or through `api_error_for_log` (which keeps its text only
//! for a request that carried nothing). Only an error a `let` binds from the API's error parser
//! (`let error = self.parse_error_for_mode(..)`) is seen as one: a clone of it under another name, or an error built
//! elsewhere, is not. Its length (`.chars().count()`,
//! `.len()`) and whether there is one (`.is_some()`, `.is_empty()`) may be logged. It reads where a value comes
//! from, so `query.workspace_id` is not a query and `query_chars = query.chars().count()` is allowed. Text a person
//! wrote is kept out of logs at debug and trace too: someone may raise the level while looking into a problem.
//!
//! The second check: no `info!`, `warn!`, `error!`, `event!` or span at info or above takes a local path: a name in
//! [`PATH_NAMES`] or ending as one in [`PATH_ENDINGS`] does (`folder_path`, `local_root_abs`, `config_dir`, `{path}`
//! in a message, ...), and so does any `.display()` or `.to_string_lossy()`. Its length (`.chars().count()`,
//! `.len()`, `.as_os_str().len()`) and its file name (`.file_name()`) may be logged. A path may still be logged at
//! debug.
//!
//! Both checks read names and methods, not types: a value under another name passes. To narrow that, a name a `let`
//! binds to such a value counts as one in that `let`'s block: `let entry = &cache_key;`, `let q = input.query.clone();`,
//! `let h = sha256_hex(&input.query);`, `let dir = Path::new(raw);`.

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
    "key",
    "hash",
    "digest",
    "fingerprint",
];

/// Names whose value is an API request's URL, its path with the query string, or its body: a
/// GET's query string and a body carry what someone searched with or asked.
const REQUEST_NAMES: &[&str] = &[
    "url",
    "uri",
    "full_url",
    "request_url",
    "api_path",
    "body",
    "body_json",
    "request_body",
    "payload",
    "raw_body",
    "json_body",
];

/// Values whose names say key or digest that come from no query: a studio question's fixed key and
/// a delivery owner's digest.
const NOT_FROM_A_QUERY: &[&str] = &["question.key", "owner.key.digest"];

/// A name whose value is a query, a key made from one, or a request that carries one.
fn from_query(name: &str) -> bool {
    QUERY_NAMES.contains(&name) || QUERY_KEY_NAMES.contains(&name) || REQUEST_NAMES.contains(&name)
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

/// The byte just past the comment, string (raw ones too) or char literal that starts at `i`, if one
/// does.
fn skip_literal(text: &[u8], i: usize) -> Option<usize> {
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
            return Some(
                text[body..]
                    .windows(end.len())
                    .position(|window| window == end.as_slice())
                    .map_or(text.len(), |at| body + at + end.len()),
            );
        }
    }
    match text[i] {
        b'/' if text.get(i + 1) == Some(&b'/') => Some(
            text[i..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(text.len(), |at| i + at),
        ),
        b'/' if text.get(i + 1) == Some(&b'*') => Some(
            text[i + 2..]
                .windows(2)
                .position(|window| window == b"*/")
                .map_or(text.len(), |at| i + 2 + at + 2),
        ),
        b'"' => {
            let mut j = i + 1;
            while j < text.len() && text[j] != b'"' {
                j += if text[j] == b'\\' { 2 } else { 1 };
            }
            Some((j + 1).min(text.len()))
        }
        b'\'' if i + 2 < text.len() && text[i + 2] == b'\'' => Some(i + 3),
        b'\'' if i + 3 < text.len() && text[i + 1] == b'\\' && text[i + 3] == b'\'' => Some(i + 4),
        _ => None,
    }
}

/// The byte just past the bracket that closes the one at `open` (`(` or `{`), skipping comments, strings (raw ones
/// too) and char literals.
fn closing(text: &[u8], open: usize) -> usize {
    let (opening, closing) = (text[open], if text[open] == b'(' { b')' } else { b'}' });
    let (mut depth, mut i) = (0usize, open);
    while i < text.len() {
        if let Some(next) = skip_literal(text, i) {
            i = next;
            continue;
        }
        match text[i] {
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

/// The first byte from `from` that is `stop` outside the brackets opened after `from`, or that
/// closes a bracket opened before it, skipping comments, strings and char literals.
fn scan_until(text: &[u8], from: usize, stop: u8) -> usize {
    let (mut depth, mut i) = (0usize, from);
    while i < text.len() {
        if let Some(next) = skip_literal(text, i) {
            i = next;
            continue;
        }
        match text[i] {
            b')' | b']' | b'}' if depth == 0 => return i,
            byte if byte == stop && depth == 0 => return i,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    text.len()
}

/// A name a `let` binds to a value of one kind, and the part of the source it holds that value in:
/// from the `let` to the end of its block.
struct Bound<'a> {
    name: &'a str,
    from: usize,
    to: usize,
}

/// Each `let` in `text` whose value is of the kind `kind` reads it as (`kind(value)`).
fn bindings(text: &str, kind: fn(&str) -> bool) -> Vec<Bound<'_>> {
    static LET: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let binding = LET.get_or_init(|| {
        regex::Regex::new(r"\blet\s+(?:mut\s+)?([a-z_][a-z0-9_]*)\s*(?::[^=;]*)?=").unwrap()
    });
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    for capture in binding.captures_iter(text) {
        let (Some(whole), Some(name)) = (capture.get(0), capture.get(1)) else {
            continue;
        };
        if bytes.get(whole.end()) == Some(&b'=') {
            continue;
        }
        let end = scan_until(bytes, whole.end(), b';');
        if kind(&text[whole.end()..end]) {
            found.push(Bound {
                name: name.as_str(),
                from: whole.start(),
                to: scan_until(bytes, end, b'}'),
            });
        }
    }
    found
}

/// The names `bound` holds at `at`.
fn bound_at<'a>(bound: &[Bound<'a>], at: usize) -> Vec<&'a str> {
    bound
        .iter()
        .filter(|binding| binding.from <= at && at < binding.to)
        .map(|binding| binding.name)
        .collect()
}

/// The whole dotted name `code` is, when `code` is that value itself: as it is, borrowed, or
/// through a method that keeps it (`&cache_key`, `input.query.clone()`, `home.join("x")`).
fn head_name(code: &str) -> Option<String> {
    static HEAD: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let head = HEAD.get_or_init(|| {
        regex::Regex::new(concat!(
            r"^\s*&?\s*(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*(?:\s*\.\s*[A-Za-z_][A-Za-z0-9_]*)*)",
            r"(?:\s*\.\s*(?:clone|to_string|to_owned|as_str|as_deref|as_ref|trim|into_owned|",
            r"to_path_buf|as_path|parent|join|with_extension|with_file_name|canonicalize|unwrap|",
            r"unwrap_or_default|expect)\s*\((?:[^()]|\([^()]*\))*\))*\s*\??\s*$",
        ))
        .unwrap()
    });
    let capture = head.captures(code)?;
    Some(capture[1].split_whitespace().collect())
}

/// `rhs` with every string literal emptied.
fn without_literals(rhs: &str) -> String {
    static LITERAL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let literal = LITERAL.get_or_init(|| regex::Regex::new(r#"(?s)"(?:[^"\\]|\\.)*""#).unwrap());
    literal.replace_all(rhs, "\"\"").into_owned()
}

/// Whether a `let`'s value is a query, a key made from one, or a request that carries one: the
/// name itself, a cache key or scope hash built for it, a digest or `format!` that takes it, or
/// the API's error to a request (which can repeat the query: "Invalid pattern query: '<query>'").
fn query_value(rhs: &str) -> bool {
    static MADE: std::sync::OnceLock<[regex::Regex; 3]> = std::sync::OnceLock::new();
    let [built, folded, refusal] = MADE.get_or_init(|| {
        [
            regex::Regex::new(r"^\s*&?\s*[\w:]*(?:cache_key\w*|scope_hash_for_\w*)\s*\(").unwrap(),
            regex::Regex::new(
                r"^\s*&?\s*(?:format!|[A-Za-z0-9_:]*(?:sha256|digest|hash|fnv)[A-Za-z0-9_]*\s*\()",
            )
            .unwrap(),
            regex::Regex::new(r"^\s*&?\s*(?:self\s*\.\s*)?[\w:]*parse_error\w*\s*\(").unwrap(),
        ]
    });
    let code = without_literals(rhs);
    let named = head_name(&code).is_some_and(|name| {
        !NOT_FROM_A_QUERY.contains(&name.as_str()) && from_query(last_segment(&name))
    });
    let folds_a_query = folded.is_match(&code) && !query_values(rhs, &[]).is_empty();
    named || built.is_match(&code) || refusal.is_match(&code) || folds_a_query
}

/// The last segment of a dotted name (`query` of `input.query`).
fn last_segment(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or_default()
}

/// Whether a `let`'s value is a local path: a path name itself, or a path made by a constructor.
fn path_value(rhs: &str) -> bool {
    static MADE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let made = MADE.get_or_init(|| {
        regex::Regex::new(concat!(
            r"^\s*&?\s*(?:std::path::)?(?:Path::new|PathBuf::from|std::env::current_dir|",
            r"env::current_dir|dirs::home_dir|home_dir|dirs::config_dir|dirs::data_dir)\s*\(",
        ))
        .unwrap()
    });
    let code = without_literals(rhs);
    let named = head_name(&code).is_some_and(|name| names_a_path(last_segment(&name)));
    named || made.is_match(&code)
}

/// The arguments of a log macro after a leading `target: ...,`, where an `event!` names its level.
fn after_target(arguments: &str) -> &str {
    let leveled = arguments.trim_start();
    let leveled = match leveled.strip_prefix("target:") {
        Some(rest) => rest.split_once(',').map_or(rest, |(_, after)| after),
        None => leveled,
    };
    leveled.trim_start().trim_start_matches("tracing::")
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

/// Each query value `arguments` (a log macro's or `#[instrument(fields(..))]`'s) takes, a name in
/// `bound` counting as one.
fn query_values(arguments: &str, bound: &[&str]) -> Vec<String> {
    use std::sync::OnceLock;
    static PATTERNS: OnceLock<[regex::Regex; 5]> = OnceLock::new();
    let [literal, field_name, length, path, inline] = PATTERNS.get_or_init(|| {
        [
            regex::Regex::new(r#"(?s)"(?:[^"\\]|\\.)*""#).unwrap(),
            regex::Regex::new(r"\b[A-Za-z_][A-Za-z0-9_.]*\s*=([^=]|$)").unwrap(),
            regex::Regex::new(
                r"(?:\bapi_error_for_log\s*\([^()]*\))|(?:[A-Za-z_][A-Za-z0-9_.]*(?:\.(?:as_str|as_deref|trim)\(\))*\.(?:len|is_empty|is_some|is_none|code)\(\))|(?:[A-Za-z_][A-Za-z0-9_.]*(?:\.(?:as_str|as_deref|trim)\(\))*\.chars\(\)\.count\(\))",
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
            if from_query(&capture[1]) || bound.contains(&&capture[1]) {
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
        let shown: String = value.as_str().split_whitespace().collect();
        if NOT_FROM_A_QUERY.contains(&shown.as_str()) {
            continue;
        }
        let named = field.is_some_and(|f| from_query(f) || bound.contains(&f.as_str()));
        if query_text || named {
            found.push(shown);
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
    let bound = bindings(text, query_value);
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
        if matches!(name, "event" | "span") && !after_target(arguments).starts_with("Level::") {
            continue;
        }
        for value in query_values(arguments, &bound_at(&bound, bang)) {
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
            for value in query_values(&arguments[fields + 7..end - 1], &bound_at(&bound, at)) {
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
    "local_root_abs",
    "file_path",
    "dir",
    "project_path",
    "home",
    "home_dir",
    "abs_path",
    "full_path",
    "repo_root",
    "workspace_root",
];

/// Name endings that say a value is a path.
const PATH_ENDINGS: &[&str] = &["_path", "_dir", "_root", "_folder"];

/// A name whose value is a local path.
fn names_a_path(name: &str) -> bool {
    PATH_NAMES.contains(&name) || PATH_ENDINGS.iter().any(|ending| name.ends_with(ending))
}

/// The log macros that write at info or above.
const INFO_OR_ABOVE: &[&str] = &[
    "info",
    "warn",
    "error",
    "info_span",
    "warn_span",
    "error_span",
];

/// Whether the log macro `name`, called with `arguments`, writes at info or above: `event!` and
/// `span!` name their level first.
fn at_info_or_above(name: &str, arguments: &str) -> bool {
    let level = after_target(arguments);
    let levels = ["Level::INFO", "Level::WARN", "Level::ERROR"];
    INFO_OR_ABOVE.contains(&name)
        || (matches!(name, "event" | "span") && levels.iter().any(|l| level.starts_with(l)))
}

/// Each path value `arguments` (a log call's at info or above) takes, a name in `bound` counting
/// as one.
fn path_values(arguments: &str, bound: &[&str]) -> Vec<String> {
    use std::sync::OnceLock;
    static PATTERNS: OnceLock<[regex::Regex; 6]> = OnceLock::new();
    let [literal, field_name, length, path, inline, shows] = PATTERNS.get_or_init(|| {
        let call = r"(?:\s*\([^()]*\))?";
        let name = format!(r"[A-Za-z_]\w*{call}(?:\s*\.\s*[A-Za-z_]\w*{call})*");
        [
            regex::Regex::new(r#"(?s)"(?:[^"\\]|\\.)*""#).unwrap(),
            regex::Regex::new(r"\b[A-Za-z_][A-Za-z0-9_.]*\s*=([^=]|$)").unwrap(),
            regex::Regex::new(&format!(
                r"(?:{name}\.as_os_str\(\)\.len\(\))|(?:{name}\.file_name\(\)(?:\.[a-z_]+\(\))*)|(?:[A-Za-z_][A-Za-z0-9_.]*(?:\.(?:as_str|as_deref|trim)\(\))*\.(?:len|is_empty|is_some|is_none)\(\))|(?:[A-Za-z_][A-Za-z0-9_.]*(?:\.(?:as_str|as_deref|trim)\(\))*\.chars\(\)\.count\(\))",
            ))
            .unwrap(),
            regex::Regex::new(
                r"[A-Za-z_][A-Za-z0-9_]*(?:\(\))?(?:\s*\.\s*[A-Za-z_][A-Za-z0-9_]*(?:\(\))?)*",
            )
            .unwrap(),
            regex::Regex::new(r"\{([A-Za-z_][A-Za-z0-9_]*)(?::[^}]*)?\}").unwrap(),
            regex::Regex::new(r"\.\s*(?:display|to_string_lossy)\s*\(\s*\)").unwrap(),
        ]
    });
    let mut found = Vec::new();
    for message in literal.find_iter(arguments) {
        for capture in inline.captures_iter(message.as_str()) {
            if names_a_path(&capture[1]) || bound.contains(&&capture[1]) {
                found.push(format!("{{{}}}", &capture[1]));
            }
        }
    }
    let code = literal.replace_all(arguments, "\"\"");
    let code = field_name.replace_all(&code, "$1");
    let code = length.replace_all(&code, "0");
    let mut flagged = Vec::new();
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
        let shown = segments
            .iter()
            .any(|segment| matches!(segment.as_str(), "display()" | "to_string_lossy()"));
        let field = segments
            .iter()
            .rev()
            .find(|segment| !segment.ends_with("()"));
        let named = field.is_some_and(|f| names_a_path(f) || bound.contains(&f.as_str()));
        if shown || named {
            flagged.push(value.range());
            found.push(value.as_str().split_whitespace().collect());
        }
    }
    // A `.display()` or `.to_string_lossy()` after a call (`home.join("x").display()`), which no
    // value above holds.
    for method in shows.find_iter(&code) {
        let held = flagged
            .iter()
            .any(|value| value.start < method.end() && method.start() < value.end);
        if !held {
            found.push(method.as_str().split_whitespace().collect());
        }
    }
    found
}

/// Every log call at info or above outside test code in `text` that takes a local path, as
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
    let bound = bindings(text, path_value);
    let mut found = Vec::new();
    for (bang, _) in text.match_indices("!(") {
        let start = text[..bang]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |at| at + 1);
        let name = &text[start..bang];
        if in_test(bang) {
            continue;
        }
        let close = closing(bytes, bang + 1);
        let arguments = &text[bang + 2..close.saturating_sub(1)];
        if !at_info_or_above(name, arguments) {
            continue;
        }
        for value in path_values(arguments, &bound_at(&bound, bang)) {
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
    assert_eq!(
        leaks(r#"debug!(%reason, key = question.key, "x");"#).len(),
        0
    );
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
    // An API's error, which can repeat what a request carried ("Invalid pattern query:
    // '<query>'"): its code, or the error through `api_error_for_log`, which keeps its text only
    // for a request that carried nothing.
    let refused = |line: &str| {
        let source = format!("fn f() {{\n let error = self.parse_error(r).await;\n {line}\n}}\n");
        leaks(&source).len()
    };
    assert_eq!(refused("debug!(\"Error response: {:?}\", error);"), 1);
    assert_eq!(refused("debug!(\"{} {:?}\", status, error.code());"), 0);
    assert_eq!(
        refused("debug!(\"{}\", api_error_for_log(&error, s, c));"),
        0
    );
}
