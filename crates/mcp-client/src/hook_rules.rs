//! Session-scoped workspace hook settings. Only the configured API can receive a call.
use reqwest::{redirect::Policy, Url};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};

const HOOK_RULES_PATH: &str = "/mcp/hook-rules";
pub const MAX_BYTES: usize = 1 << 20;

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct HookRules {
    pub version: u32,
    pub ttl_secs: u64,
    pub classes: Vec<CommandClass>,
    /// Optional fallback. Its patterns only see the command line. An old
    /// client ignores this field instead of matching without the condition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numeric_output_class: Option<CommandClass>,
    pub rules: Vec<serde_json::Value>,
    pub calls: Calls,
    pub budgets: Budgets,
    /// The optional parts of a request's body this server takes. A server
    /// refuses a body with a field it does not know, so a part that is not
    /// named here is never sent.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub takes: Vec<String>,
}

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct CommandClass {
    pub id: String,
    pub patterns: Vec<String>,
}

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct Calls {
    pub stop: Option<Call>,
    pub after_tools: Option<AfterTools>,
    pub upload: Option<Upload>,
}

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct Call {
    pub url: String,
    pub budget_ms: u64,
    pub detail: String,
}

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct AfterTools {
    pub every: u64,
    pub url: String,
    pub detail: String,
}

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct Upload {
    pub url: String,
    /// How long an entry may wait to be sent, where the server says so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub every_secs: Option<u64>,
}

impl Upload {
    /// How long an entry may wait to be sent. `None`: until enough of them wait or the turn ends. A server can ask for
    /// no less than five seconds.
    pub fn every(&self) -> Option<Duration> {
        self.every_secs
            .map(|secs| Duration::from_secs(secs.clamp(5, 300)))
    }
}

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(default)]
pub struct Budgets {
    pub notes_per_turn: u32,
    pub denies_per_turn: u32,
    pub stop_blocks_per_turn: u32,
    pub note_chars: usize,
}

fn same_api(api: &Url, value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.origin() == api.origin()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

/// How a command's line goes on after the part that its class names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Then {
    /// With `&&` and nothing else: what follows runs only if that part
    /// succeeded.
    And,
    /// With anything else: the line's exit status is not that part's own.
    More,
}

/// How `line` goes on after byte `from`, or `None` where it ends there. An
/// operator inside a quoted argument is none, unless `from` is inside the same
/// quotes: the quoted text is a line of its own then.
fn goes_on(line: &str, from: usize) -> Option<Then> {
    let bytes = line.as_bytes();
    let something_after = |at: usize| {
        let nothing = |b: &u8| b.is_ascii_whitespace() || matches!(b, b'\'' | b'"');
        !bytes[at..].iter().all(nothing)
    };
    let (mut quote, mut own, mut and) = (None, None, false);
    let mut at = 0;
    while at < bytes.len() {
        if at <= from {
            own = quote;
        }
        let (byte, next) = (bytes[at], bytes.get(at + 1));
        if quote == Some(byte) {
            quote = None;
        } else if quote.is_none() && matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
        } else if byte == b'\\' && quote != Some(b'\'') {
            at += 1;
        } else if at >= from && (quote.is_none() || quote == own) {
            let before = at.checked_sub(1).map(|i| bytes[i]);
            match byte {
                b'&' if next == Some(&b'&') => {
                    and = true;
                    at += 1;
                    while bytes.get(at + 1).is_some_and(u8::is_ascii_whitespace) {
                        at += 1;
                    }
                }
                // `2>&1`, `<&3` and `&> file` only say where a stream goes.
                b'&' if matches!(before, Some(b'>' | b'<')) || next == Some(&b'>') => {}
                b'&' | b'|' => return Some(Then::More),
                b';' | b'\n' if something_after(at + 1) => return Some(Then::More),
                b'#' if before.is_some_and(|b| b.is_ascii_whitespace()) => {
                    while bytes.get(at + 1).is_some_and(|b| *b != b'\n') {
                        at += 1;
                    }
                }
                _ => {}
            }
        }
        at += 1;
    }
    and.then_some(Then::And)
}

/// Says of the commands of one request how their lines go on. Each pattern is
/// compiled once.
pub struct Continuations<'a> {
    rules: &'a HookRules,
    compiled: HashMap<String, Vec<regex::Regex>>,
}

impl Continuations<'_> {
    pub fn after(&mut self, class: &str, command: &str) -> Option<Then> {
        let rules = self.rules;
        let patterns = self.compiled.entry(class.to_owned()).or_insert_with(|| {
            let of_class = rules.classes.iter().filter(|c| c.id == class);
            of_class
                .flat_map(|c| &c.patterns)
                .filter_map(|p| {
                    let sized = regex::RegexBuilder::new(p).size_limit(1 << 20).build();
                    sized.ok()
                })
                .collect()
        });
        if patterns.is_empty() {
            return None;
        }
        // One that fits no pattern now was named by rules that were replaced
        // since, and which part of the line they named cannot be told.
        patterns
            .iter()
            .find_map(|p| p.find(command))
            .map_or(Some(Then::More), |part| goes_on(command, part.end()))
    }
}

impl CommandClass {
    fn compile(&self) -> Option<regex::RegexSet> {
        if self.id.is_empty()
            || self.patterns.len() > 64
            || self.patterns.iter().any(|p| p.chars().count() > 8192)
        {
            return None;
        }
        regex::RegexSetBuilder::new(&self.patterns)
            .size_limit(1 << 20)
            .build()
            .ok()
    }
}

impl HookRules {
    fn read(bytes: &[u8], api: &str) -> Option<Self> {
        let mut rules = serde_json::from_slice::<Self>(bytes).ok()?.checked(api)?;
        rules.classes.retain(|c| c.compile().is_some());
        Some(rules)
    }

    /// Recheck cached destinations before use as well as on receipt.
    pub fn checked(mut self, api: &str) -> Option<Self> {
        let base = Url::parse(api).ok()?;
        if self.version != 1 {
            return None;
        }
        self.classes.truncate(32);
        self.calls.stop = self
            .calls
            .stop
            .filter(|c| same_api(&base, &c.url).is_some());
        self.calls.after_tools = self
            .calls
            .after_tools
            .filter(|c| same_api(&base, &c.url).is_some());
        self.calls.upload = self
            .calls
            .upload
            .filter(|c| same_api(&base, &c.url).is_some());
        Some(self)
    }

    fn takes(&self, part: &str) -> bool {
        self.takes.iter().any(|taken| taken == part)
    }

    /// Whether a request may name the runs its session reported.
    pub fn takes_runs(&self) -> bool {
        self.takes("runs")
    }

    /// What says how the commands of a request go on, or `None` where the
    /// server takes no such part.
    pub fn continuations(&self) -> Option<Continuations<'_>> {
        self.takes("then").then(|| Continuations {
            rules: self,
            compiled: HashMap::new(),
        })
    }

    pub fn class_of(&self, command: &str) -> Option<&str> {
        self.classes
            .iter()
            .take(32)
            .find(|c| c.compile().is_some_and(|r| r.is_match(command)))
            .map(|c| c.id.as_str())
    }

    /// A fixed local predicate checks a bounded prefix of standard output.
    /// Neither the text nor a number is copied into the returned class.
    /// In particular, workspace patterns never run on the output.
    pub fn class_with_stdout(&self, command: &str, stdout: &str) -> Option<&str> {
        if let Some(id) = self.class_of(command) {
            return Some(id);
        }
        let class = self.numeric_output_class.as_ref()?;
        if stdout.is_empty() || !class.compile()?.is_match(command) {
            return None;
        }
        static QUANTITY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?im-u)(?:^[ \t]*[0-9]+(?:\.[0-9]+)?[ \t]*$|",
                r"\b(?:count|total|size|duration|latency|elapsed|rows|bytes|items|errors|requests|p[0-9]{2})\b",
                r#"[ "'\t:=]+[0-9]+|"#,
                r"\b[0-9]+(?:\.[0-9]+)?[ \t]*(?:%|(?:ns|us|ms|s|minutes?|seconds?|bytes?|",
                r"[kmgt]i?b|rows?|files?|items?|requests?|errors?|passed|failed)\b))"
            )).expect("fixed numeric output syntax")
        });
        let sample = &stdout[..stdout.floor_char_boundary(16 * 1024)];
        QUANTITY.is_match(sample).then_some(class.id.as_str())
    }
}

pub struct Client<'a> {
    pub api_url: &'a str,
    pub api_key: &'a str,
    pub workspace_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub timeout: Duration,
}

/// The id the server gave a request, as its answer names it. Only a plain id
/// is taken, since it is written to a file on this machine: at most 64
/// letters, digits, `-` and `_`.
pub fn request_id(answer: &reqwest::Response) -> Option<String> {
    let id = answer.headers().get("x-request-id")?.to_str().ok()?;
    ((1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
    .then(|| id.to_owned())
}

impl Client<'_> {
    /// The answer to a request the server took.
    pub async fn post(&self, url: &str, body: &impl Serialize) -> Option<reqwest::Response> {
        self.answer(url, body)
            .await
            .filter(|answer| answer.status().is_success())
    }

    /// The server's answer, whatever its status.
    pub async fn answer(&self, url: &str, body: &impl Serialize) -> Option<reqwest::Response> {
        self.request(reqwest::Method::POST, url)?
            .json(body)
            .send()
            .await
            .ok()
    }

    fn request(
        &self,
        method: reqwest::Method,
        destination: &str,
    ) -> Option<reqwest::RequestBuilder> {
        let url = same_api(&Url::parse(self.api_url).ok()?, destination)?;
        if self.api_key.trim().is_empty() {
            return None;
        }
        let http = crate::http::client_builder()
            .redirect(Policy::none())
            .build()
            .ok()?;
        let mut req = http
            .request(method, url)
            .timeout(self.timeout)
            .headers(crate::client::loopback_api_forwarder_headers(self.api_url))
            .header("X-API-Key", self.api_key);
        if let Some(id) = self.workspace_id {
            req = req.header("X-Workspace-Id", id);
        }
        if let Some(id) = self.project_id {
            req = req.header("X-Project-Id", id);
        }
        Some(req)
    }
}

pub async fn fetch(
    client: &Client<'_>,
    session_key: &str,
    repo_key: Option<&str>,
) -> mcp_types::Result<Option<HookRules>> {
    let url = format!(
        "{}/api/v1{HOOK_RULES_PATH}",
        client.api_url.trim_end_matches('/')
    );
    let Some(request) = client.request(reqwest::Method::GET, &url) else {
        return Ok(None);
    };
    let query = [
        ("session_key", Some(session_key)),
        ("repo_key", repo_key),
        ("workspace_id", client.workspace_id),
        ("project_id", client.project_id),
    ];
    let Ok(response) = request.query(&query).send().await else {
        return Ok(None);
    };
    if !response.status().is_success() {
        return Ok(None);
    }
    Ok(crate::client::RawResponse::read(response, MAX_BYTES)
        .await
        .ok()
        .and_then(|r| HookRules::read(&r.bytes, client.api_url)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const API: &str = "https://example.org";

    fn rules(mut value: serde_json::Value) -> HookRules {
        value["version"] = json!(1);
        HookRules::read(&value.to_string().into_bytes(), API).unwrap()
    }

    #[test]
    fn a_url_on_another_host_is_dropped() {
        for url in [
            "https://elsewhere.example",
            "http://example.org",
            "https://example.org:444",
            "https://example.org@elsewhere.example",
            "https://key@example.org",
            "/local",
            "file:///tmp",
        ] {
            let calls = rules(json!({"calls":{"stop":{"url":url},"upload":{"url":url},"after_tools":{"url":url}}})).calls;
            assert!(calls.stop.is_none() && calls.upload.is_none() && calls.after_tools.is_none());
        }
        assert!(
            rules(json!({"calls":{"stop":{"url":"https://EXAMPLE.org:443/echo"}}}))
                .calls
                .stop
                .is_some()
        );
    }

    #[test]
    fn output_condition_is_optional_and_never_runs_remote_patterns_on_output() {
        let input = json!({"numeric_output_class":{"id":"q","patterns":["^show data$"]}});
        let r = rules(input);
        for value in ["", "show data", "job 123", "version 1.3.5", "a file"] {
            assert_eq!(r.class_with_stdout("show data", value), None);
        }
        for value in ["3.8 ms", "12.4%", "total: 456", "size = 123 MiB", "45"] {
            assert_eq!(r.class_with_stdout("show data", value), Some("q"));
            assert_eq!(r.class_with_stdout("other", value), None);
        }
        let long = format!("{}🍀 15 ms", "a".repeat(16383));
        assert_eq!(r.class_with_stdout("show data", &long), None);
        assert_eq!(
            rules(json!({})).class_with_stdout("show data", "21 ms"),
            None
        );
    }

    #[test]
    fn a_line_says_how_it_goes_on_after_the_part_its_class_names() {
        let rules = rules(json!({"takes":["then"],"classes":[
            {"id":"t","patterns":[r"^(?:run -- ')?echo\b", r"^printf\b"]},
            {"id":"whole","patterns":["^date$"]}]}));
        let mut lines = rules.continuations().unwrap();
        for command in [
            "echo",
            "echo one two",
            "echo one > file 2>&1",
            "echo one &> file",
            "echo one <&3",
            "echo one;",
            "echo one \n",
            r#"echo 'one | two; three' "four && five""#,
            r"echo one\;two \| three",
            "echo one # first; then | more",
            "run -- 'echo one'",
            "run -- 'echo one;'",
            "printf one",
        ] {
            assert_eq!(lines.after("t", command), None, "{command}");
        }
        for command in [
            "echo one && ls",
            "echo one 2>&1 && ls && ls",
            "echo one &&\n  ls",
            "echo one \\\n && ls",
            "run -- 'echo one && ls'",
            "run -- 'echo one' && ls",
        ] {
            assert_eq!(lines.after("t", command), Some(Then::And), "{command}");
        }
        for command in [
            "echo one | tail",
            "echo one 2>&1 | tail",
            "echo one |& tail",
            "echo one || true",
            "echo one; ls",
            "echo one\nls",
            "echo one &",
            "echo one & ls",
            "echo one && ls; date",
            "echo one && ls | tail",
            r#"echo "one" | tail"#,
            "run -- 'echo one | tail'",
            "run -- 'echo one' | tail",
            // It was named by rules that are gone.
            "cat one",
        ] {
            assert_eq!(lines.after("t", command), Some(Then::More), "{command}");
        }
        assert_eq!(lines.after("whole", "date"), None);
        assert_eq!(lines.after("another", "echo one | tail"), None);
        let words = serde_json::to_value([Then::And, Then::More]).unwrap();
        assert_eq!(words, json!(["and", "more"]));
        let older = self::rules(json!({"takes":["runs"]}));
        assert!(older.continuations().is_none());
    }

    #[test]
    fn a_server_may_ask_for_entries_sooner_and_not_for_a_flood() {
        let every = |value: serde_json::Value| {
            let url = format!("{API}/echo");
            let mut upload = json!({ "url": url });
            if !value.is_null() {
                upload["every_secs"] = value;
            }
            rules(json!({"calls":{"upload":upload}}))
                .calls
                .upload
                .unwrap()
                .every()
        };
        assert_eq!(every(json!(null)), None);
        for (asked, kept) in [(0, 5), (1, 5), (5, 5), (30, 30), (86_400, 300)] {
            assert_eq!(every(json!(asked)), Some(Duration::from_secs(kept)));
        }
    }

    #[test]
    fn a_class_over_its_limits_is_dropped() {
        for patterns in [
            json!(vec!["abc"; 65]),
            json!(["a".repeat(8193)]),
            json!(["x", "("]),
            json!(["a{10000000}"]),
        ] {
            assert!(rules(json!({"classes":[{"id":"t","patterns":patterns}]}))
                .classes
                .is_empty());
        }
        assert_eq!(
            rules(json!({"classes":vec![json!({"id":"t","patterns":["a"]});33]}))
                .classes
                .len(),
            32
        );
    }

    #[test]
    fn a_command_is_classed_by_its_first_matching_pattern() {
        let r = rules(
            json!({"classes":[{"id":"t","patterns":["^echo "]},{"id":"u","patterns":["hi$"]}]}),
        );
        assert_eq!(r.class_of("echo hi"), Some("t"));
        assert_eq!(r.class_of("hi"), Some("u"));
        assert_eq!(r.class_of("echo"), None);
    }

    #[test]
    fn runs_are_taken_only_by_a_server_that_says_so() {
        for (answer, takes) in [
            (json!({}), false),
            (json!({"takes":[]}), false),
            (json!({"takes":["run","RUNS","entries"]}), false),
            (json!({"takes":["entries","runs"]}), true),
        ] {
            let read = rules(answer.clone());
            assert_eq!(read.takes_runs(), takes, "{answer}");
            // The copy kept on this machine says the same.
            let kept = serde_json::to_vec(&read).unwrap();
            assert_eq!(HookRules::read(&kept, API).unwrap().takes_runs(), takes);
        }
        let kept = serde_json::to_value(rules(json!({}))).unwrap();
        assert!(kept.get("takes").is_none());
    }

    #[test]
    fn anything_unreadable_is_no_rules() {
        for text in [
            "",
            "{",
            "null",
            "{}",
            r#"{"version":1,"classes":false}"#,
            r#"{"version":2}"#,
        ] {
            assert!(HookRules::read(text.as_bytes(), API).is_none());
        }
    }
}
