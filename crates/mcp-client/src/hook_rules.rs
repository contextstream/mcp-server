//! Session-scoped workspace hook settings. Only the configured API can receive a call.
use crate::{script_output, shell_line};
use reqwest::{redirect::Policy, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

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

/// Up to this length the small engine reads a command. It is ready ten times
/// sooner than the other one, and a hook after a command waits for little else.
/// For each character it then takes longer.
const SHORT: usize = 4 * 1024;

/// How many commands of one line are told of.
const MOST_PARTS: usize = 8;

/// One command of a line, as a request tells of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Part {
    pub class: String,
    /// How it ended. `None`: the line's exit status does not say.
    pub ok: Option<bool>,
    /// The digest of the words of the command and of the folder it ran in, and
    /// of a line that is no more than that.
    pub command_sha256: String,
}

/// Reads the lines of one request. The patterns are compiled once, when a line
/// first needs them.
pub struct Lines<'a> {
    rules: &'a HookRules,
    small: Option<Vec<Small>>,
}

/// The patterns of a class in the small engine, where it knows them all.
type Small = Option<Vec<regex_lite::Regex>>;

impl Lines<'_> {
    fn class_of(&mut self, command: &str) -> Option<String> {
        let classes = self.rules.classes.iter().take(32);
        let small = self
            .small
            .get_or_insert_with(|| classes.clone().map(CommandClass::small).collect());
        classes
            .zip(small)
            .find(|(class, small)| class.fits(small, command))
            .map(|(class, _)| class.id.clone())
    }

    /// The commands of `line` that have a class, where that says more than what
    /// is sent of the line as a whole: its `class`, if the rules still know it,
    /// and how it ended (`ok`). An empty list says that none has one.
    pub fn parts(
        &mut self,
        line: &str,
        class: Option<&str>,
        ok: Option<bool>,
    ) -> Option<Vec<Part>> {
        let rules = self.rules;
        let known = |id: &&str| rules.classes.iter().any(|class| class.id == *id);
        let by_its_output = |id: &&str| {
            let numeric = rules.numeric_output_class.as_ref();
            numeric.is_some_and(|class| class.id == *id)
        };
        let class = class.filter(known).filter(|id| !by_its_output(id));
        let digest = |text: &str| hex::encode(Sha256::digest(text.as_bytes()));
        let whole = |ok| Part {
            class: class.unwrap_or_default().to_owned(),
            ok,
            command_sha256: digest(line),
        };
        let Some(commands) = shell_line::commands(line, ok) else {
            // Whatever it was, nobody can tell what its status is about.
            return class.map(|_| vec![whole(None)]);
        };
        let script = commands.iter().any(|command| command.script);
        let mut parts = Vec::new();
        for command in commands {
            if let Some(class) = self.class_of(&command.plain) {
                parts.push(Part {
                    class,
                    ok: command.ok,
                    command_sha256: digest(&format!("{}{}", command.folder, command.text)),
                });
            }
        }
        // What a script printed says which check it ran, and not how that ended.
        if script && class.is_some_and(|id| self.class_of(line).as_deref() != Some(id)) {
            parts.push(whole(None));
        }
        // What a status says is mostly of the last ones.
        parts.drain(..parts.len().saturating_sub(MOST_PARTS));
        let more = match &parts[..] {
            [] => class.is_some(),
            [only] => *only != whole(ok),
            _ => true,
        };
        more.then_some(parts)
    }
}

impl CommandClass {
    fn within_limits(&self) -> bool {
        !self.id.is_empty()
            && self.patterns.len() <= 64
            && self.patterns.iter().all(|p| p.chars().count() <= 8192)
    }

    fn small(&self) -> Small {
        let small = |pattern: &String| {
            let mut builder = regex_lite::RegexBuilder::new(pattern);
            builder.size_limit(1 << 20).build().ok()
        };
        let patterns = self.patterns.iter().map(small);
        self.within_limits().then(|| patterns.collect())?
    }

    fn fits(&self, small: &Small, command: &str) -> bool {
        match small {
            Some(patterns) if command.len() <= SHORT => {
                patterns.iter().any(|pattern| pattern.is_match(command))
            }
            _ => self.compile().is_some_and(|set| set.is_match(command)),
        }
    }

    fn compile(&self) -> Option<regex::RegexSet> {
        if !self.within_limits() {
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

    /// Whether a request may say which conversation it is from, and that the
    /// conversation is not saved.
    pub fn takes_saving(&self) -> bool {
        self.takes("saving")
    }

    /// What reads the lines of a request, or `None` where the server takes
    /// no more than one class for each.
    pub fn lines(&self) -> Option<Lines<'_>> {
        self.takes("parts").then_some(Lines {
            rules: self,
            small: None,
        })
    }

    pub fn class_of(&self, command: &str) -> Option<&str> {
        self.classes
            .iter()
            .take(32)
            .find(|class| {
                let small = (command.len() <= SHORT).then(|| class.small()).flatten();
                class.fits(&small, command)
            })
            .map(|c| c.id.as_str())
    }

    /// The class of the check that a script says it ran, where the rules have
    /// it and the server takes what a line ran.
    fn check_of_a_script(&self, command: &str, stdout: &str) -> Option<&str> {
        if stdout.is_empty() || !self.takes("parts") {
            return None;
        }
        let named = script_output::check_named_in(stdout)?;
        let class = self.classes.iter().find(|class| class.id == named)?;
        let commands = shell_line::commands(command, Some(true))?;
        commands
            .iter()
            .any(|command| command.script)
            .then_some(&class.id)
    }

    /// Whether an edit of `path` is told of as one of documentation, where the
    /// server takes that: a check of the code from before it still holds.
    pub fn class_of_an_edit(&self, path: &str) -> Option<&'static str> {
        let name = path.rsplit(['/', '\\']).next()?;
        let (_, ending) = name.rsplit_once('.')?;
        let documentation = ["md", "markdown", "rst", "adoc"]
            .iter()
            .any(|known| ending.eq_ignore_ascii_case(known));
        (documentation && self.takes("docs")).then_some("docs")
    }

    /// A fixed local predicate checks a bounded prefix of standard output.
    /// Neither the text nor a number is copied into the returned class.
    /// In particular, workspace patterns never run on the output.
    pub fn class_with_stdout(&self, command: &str, stdout: &str) -> Option<&str> {
        if let Some(id) = self.class_of(command) {
            return Some(id);
        }
        if let Some(id) = self.check_of_a_script(command, stdout) {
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
    fn a_script_that_names_its_check_ran_one_without_a_result() {
        let some = json!({"takes":["parts"], "classes":[
            {"id":"lint_masked","patterns":["^gofmt$"]}, {"id":"p","patterns":["^push$"]}]});
        let r = rules(some.clone());
        let said = "rustfmt 0 region 0 on private";
        for line in [
            "./quick.sh .",
            "bash $TOOLS/quick.sh .",
            "cd web && python3 all.py; date",
        ] {
            assert_eq!(r.class_with_stdout(line, said), Some("lint_masked"));
            let mut lines = r.lines().unwrap();
            let parts = lines.parts(line, Some("lint_masked"), Some(true)).unwrap();
            assert_eq!(parts.len(), 1, "{line}");
            assert_eq!(
                (parts[0].class.as_str(), parts[0].ok),
                ("lint_masked", None)
            );
        }
        // Beside a command that has a class of its own.
        let mut lines = r.lines().unwrap();
        let both = lines
            .parts("./quick.sh && push", Some("lint_masked"), Some(true))
            .unwrap();
        let both: Vec<_> = both
            .iter()
            .map(|part| (part.class.as_str(), part.ok))
            .collect();
        assert_eq!(both, [("p", Some(true)), ("lint_masked", None)]);
        // A text about a check, another check, and a server that does not take it.
        for line in ["cat quick.sh", "rg clippy", "echo ./quick.sh"] {
            assert_eq!(r.class_with_stdout(line, said), None, "{line}");
        }
        assert_eq!(r.class_with_stdout("./quick.sh", "12 passed"), None);
        let mut older = some;
        older["takes"] = json!([]);
        assert_eq!(rules(older).class_with_stdout("./quick.sh", said), None);
    }

    #[test]
    fn an_edit_of_documentation_is_told_of_where_that_is_taken() {
        let r = rules(json!({"takes":["parts","docs"]}));
        for path in ["/w/README.md", "docs/a.RST", "C:\\w\\notes.adoc"] {
            assert_eq!(r.class_of_an_edit(path), Some("docs"), "{path}");
            assert_eq!(
                rules(json!({"takes":["parts"]})).class_of_an_edit(path),
                None
            );
        }
        for path in [
            "src/a.rs",
            "requirements.txt",
            "page.mdx",
            "docs/build",
            "a.md/b.rs",
        ] {
            assert_eq!(r.class_of_an_edit(path), None, "{path}");
        }
    }

    #[test]
    fn each_command_of_a_line_is_told_of_with_its_own_class_and_end() {
        let rules = rules(json!({"takes":["parts"],
            "numeric_output_class":{"id":"n","patterns":["^show "]},
            "classes":[{"id":"t","patterns":[r"^check\b", r"^verify\b"]},
                {"id":"b","patterns":["^make$"]},{"id":"n","patterns":["^count$"]}]}));
        let mut lines = rules.lines().unwrap();
        let mut told = |line: &str, class: Option<&str>, ok: bool| {
            lines.parts(line, class, Some(ok)).map(|parts| {
                let short = |part: Part| (part.class, part.ok);
                parts.into_iter().map(short).collect::<Vec<_>>()
            })
        };
        let part = |class: &str, ok: Option<bool>| (class.to_owned(), ok);
        // One command says it all with the class it has.
        for line in ["check", "check one 'a; b'", "cd web && check"] {
            assert_eq!(told(line, Some("t"), true), None, "{line}");
        }
        for (line, class) in [
            ("ls", None),
            ("ls | tail", None),
            ("ls", Some("shell")),
            // This class came from what the command printed.
            ("show it | tail", Some("n")),
        ] {
            assert_eq!(told(line, class, true), None, "{line}");
        }
        for (line, class, well, badly) in [
            (
                "check && make",
                Some("t"),
                vec![part("t", Some(true)), part("b", Some(true))],
                vec![part("t", None), part("b", None)],
            ),
            (
                "ls -a && check && echo ok",
                None,
                vec![part("t", Some(true))],
                vec![part("t", None)],
            ),
            (
                "check | tail",
                Some("t"),
                vec![part("t", None)],
                vec![part("t", None)],
            ),
            (
                "cd web && check > out",
                Some("t"),
                vec![part("t", Some(true))],
                vec![part("t", Some(false))],
            ),
            // The class was not this line's: it has no command of any.
            ("ls; echo check", Some("t"), vec![], vec![]),
            // Nobody can read it.
            (
                "check 'one",
                Some("t"),
                vec![part("t", None)],
                vec![part("t", None)],
            ),
            // The rules had run out when it ran, and are there again.
            (
                "check",
                Some("shell"),
                vec![part("t", Some(true))],
                vec![part("t", Some(false))],
            ),
        ] {
            assert_eq!(told(line, class, true), Some(well), "{line}");
            assert_eq!(told(line, class, false), Some(badly), "{line}");
        }
        let many = told(&"check;".repeat(40), Some("t"), true).unwrap();
        assert_eq!(many.len(), MOST_PARTS);
        assert_eq!(many.last(), Some(&part("t", Some(true))));
        // The same command in the same folder has one digest, whatever stands beside it.
        let digest = |line: &str| {
            let mut lines = rules.lines().unwrap();
            let parts = lines.parts(line, Some("shell"), None).unwrap();
            parts
                .into_iter()
                .find(|p| p.class == "t")
                .unwrap()
                .command_sha256
        };
        let plain = digest("check a");
        assert_eq!(plain, hex::encode(Sha256::digest(b"check a")));
        for line in [
            "make && check a; ls",
            "check  a 2>&1",
            "timeout 9 check a > out",
        ] {
            assert_eq!(plain, digest(line), "{line}");
        }
        assert_eq!(
            digest("cd web && check a"),
            digest("cd web && make && check a")
        );
        assert_ne!(plain, digest("cd web && check a"));
        assert_ne!(plain, digest("check b"));
        let older = self::rules(json!({"takes":["runs"]}));
        assert!(older.lines().is_none());
    }

    #[test]
    fn a_long_command_and_a_pattern_the_small_engine_does_not_know_are_read_all_the_same() {
        let rules = rules(json!({"takes":["parts"],"classes":[
            {"id":"t","patterns":[r"^check\b(?:[ \t]+[^\s'\x22]+)*[ \t]*$"]},
            {"id":"u","patterns":[r"^\p{Lu}+$"]},
            {"id":"broken","patterns":["("]}]}));
        assert!(rules.classes[1].small().is_none());
        let long = format!("check {}", "word ".repeat(2 * SHORT));
        for (command, class) in [
            ("check", Some("t")),
            (&long, Some("t")),
            ("check 'a'", None),
            ("ÉTÉ", Some("u")),
            ("été", None),
        ] {
            assert_eq!(rules.class_of(command), class);
            assert_eq!(rules.lines().unwrap().class_of(command).as_deref(), class);
        }
    }

    #[test]
    fn a_part_holds_a_class_an_end_and_a_digest_and_no_text() {
        let rules = rules(json!({"takes":["parts"],"classes":[{"id":"t","patterns":["^check"]}]}));
        let parts = rules
            .lines()
            .unwrap()
            .parts("check private && ls private", Some("t"), Some(true))
            .unwrap();
        let sent = serde_json::to_value(&parts[0]).unwrap();
        assert_eq!(sent.as_object().unwrap().len(), 3);
        assert_eq!((&sent["class"], &sent["ok"]), (&json!("t"), &json!(true)));
        assert!(!sent.to_string().contains("private"));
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
    fn runs_and_saving_are_taken_only_by_a_server_that_says_so() {
        let taken = |rules: &HookRules| (rules.takes_runs(), rules.takes_saving());
        for (answer, takes) in [
            (json!({}), (false, false)),
            (json!({"takes":[]}), (false, false)),
            (
                json!({"takes":["run","RUNS","entries","save","Saving"]}),
                (false, false),
            ),
            (json!({"takes":["entries","runs"]}), (true, false)),
            (json!({"takes":["saving"]}), (false, true)),
        ] {
            let read = rules(answer.clone());
            assert_eq!(taken(&read), takes, "{answer}");
            // The copy kept on this machine says the same.
            let kept = serde_json::to_vec(&read).unwrap();
            assert_eq!(taken(&HookRules::read(&kept, API).unwrap()), takes);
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
