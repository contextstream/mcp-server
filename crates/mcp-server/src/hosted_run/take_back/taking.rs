//! One call that takes the test executables back: what its hello asks, what comes back, and what
//! the call's outcome comes to.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use mcp_client::frames::{self, Acknowledged, Acknowledger, Event};
use mcp_tools::domains::hosted_tools::{Driven, NoResult};
use serde_json::{json, Value};

use super::super::{Remote, RemoteRunReceipt};
use super::store::{self, Failure, Incoming};
use super::TakeBack;

/// The kind of file `run --tests-here` takes back.
pub(super) const KIND: &str = "cargo-test-executables";

/// This machine, as the service compares it with its own before it builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Host {
    pub triple: String,
    pub glibc: String,
}

impl Host {
    /// This machine: its target and the version of its C library, or why the service could not
    /// compare them with its own.
    pub fn here() -> Result<Self, String> {
        // SAFETY: glibc's own call: it takes nothing and returns its version, a static C string.
        let glibc = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
        Self::checked(
            &format!("{}-unknown-linux-gnu", std::env::consts::ARCH),
            &glibc.to_string_lossy(),
        )
    }

    /// `triple` and `glibc` when they are in the form the service compares: short plain words,
    /// and the version a dotted number.
    fn checked(triple: &str, glibc: &str) -> Result<Self, String> {
        let plain = |word: &str| {
            word.len() <= 64
                && word
                    .bytes()
                    .next()
                    .is_some_and(|first| first.is_ascii_alphanumeric())
                && word.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-')
                })
        };
        let dotted = glibc.split('.').count() <= 4
            && glibc.split('.').all(|part| {
                (1..=4).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
            });
        if !plain(triple) {
            return Err(format!(
                "this machine's target {triple:?} is not one the service compares"
            ));
        }
        if !plain(glibc) || !dotted {
            return Err(format!(
                "this machine's C library gives its version as {glibc:?}, which the service does not compare"
            ));
        }
        Ok(Self {
            triple: triple.to_string(),
            glibc: glibc.to_string(),
        })
    }
}

/// An executable a call brought back, or found here already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Executable {
    /// Its file name in the take-back folder.
    pub name: String,
    /// Its package's folder, relative to the checkout's root (`""` for the root).
    pub package: String,
}

/// The executables of a call, all here and verified, in the order the service named them.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Taken {
    pub executables: Vec<Executable>,
    /// The path the tree had where it was built: the executables carry it.
    pub tree_at: PathBuf,
    /// How long the run on the service took.
    pub built: Option<f64>,
    /// Output of the call was shown.
    pub shown: bool,
}

/// What a call's outcome comes to.
#[derive(Debug, PartialEq)]
pub(super) enum Verdict {
    /// Every executable is here and verified: they run.
    Run(Taken),
    /// The stream was cut, or an executable did not come whole: the call is made once more.
    Again(String),
    /// The command runs here as typed: why, and whether the call's output was shown.
    Here(String, bool),
    /// Cargo failed on the runner: its output was shown, its exit and last line are the command's,
    /// and nothing runs here.
    Failed(i32, String, Option<RemoteRunReceipt>),
    /// It ends as `run` ends any call that came out so: a stop, no credits, a failed build that
    /// its host doubts.
    AsRun(Remote, bool),
}

/// Asked of the path the service has the checkout at, before it compiles there: why what is built
/// at it could not run here, when it could not.
pub(super) type RunsAt<'a> = &'a (dyn Fn(&Path) -> Result<(), String> + Sync);

/// One call that takes the test executables back.
pub(super) struct Taking<'a> {
    host: Host,
    have: BTreeMap<String, String>,
    dir: PathBuf,
    /// Asked before the service compiles; none where the executables are not to run.
    runs_at: Option<RunsAt<'a>>,
    /// Why what the service was about to build could not run here: the call was stopped for it.
    for_nothing: Option<String>,
    /// The executable whose frames are coming.
    open: Option<Open>,
    /// The name and the path of each executable the call began.
    begun: Vec<(String, String)>,
    /// The executables that came whole or were here already, in the order the service named them.
    executables: Vec<Executable>,
    /// The first thing that went wrong with them.
    trouble: Option<Failure>,
    /// The service's result frame.
    result: Option<Value>,
    /// The stream ended by itself before a result: it was cut.
    cut: bool,
    /// An executable began to come back: the run was over and its transfer under way.
    began: bool,
    /// Output of the call was shown.
    wrote: bool,
    /// Where the service is told how many bytes of the call's `A` frames were taken.
    acknowledger: Acknowledger,
    /// The end of that the call's stream sends from.
    acknowledged: Acknowledged,
    /// The bytes of the call's `A` frames that nothing waits on any more: those of every
    /// executable whose frames ended, and those nothing took. The service is told this and,
    /// while an executable comes, what its decoder has taken of it besides. A call made once
    /// more is another [`Taking`], and counts from nothing.
    done: u64,
}

/// An executable whose `artifact` frame came and whose end has not.
struct Open {
    announced: Announced,
    /// Where its bytes go: none for one here already, or one that could not be begun.
    incoming: Option<Incoming>,
    /// The bytes of its `A` frames that were passed on to `incoming`.
    arrived: u64,
}

impl<'a> Taking<'a> {
    /// A call from this `host`, with `have` in the take-back folder `dir`.
    pub fn new(host: Host, have: BTreeMap<String, String>, dir: PathBuf) -> Self {
        let (acknowledger, acknowledged) = frames::acknowledgements();
        Self {
            host,
            have,
            dir,
            runs_at: None,
            for_nothing: None,
            open: None,
            begun: Vec::new(),
            executables: Vec::new(),
            trouble: None,
            result: None,
            cut: false,
            began: false,
            wrote: false,
            acknowledger,
            acknowledged,
            done: 0,
        }
    }

    /// The same call, stopped before the service compiles where `runs_at` says that what it builds
    /// could not run here.
    pub fn stopped_unless(mut self, runs_at: RunsAt<'a>) -> Self {
        self.runs_at = Some(runs_at);
        self
    }

    /// The service says where it has the checkout, before it compiles there. False where what it
    /// would build could not run here. A word that is no path of a folder says nothing.
    fn told(&mut self, tree_at: &str) -> bool {
        let at = Path::new(tree_at);
        let Some(runs_at) = self.runs_at.filter(|_| at.is_absolute()) else {
            return true;
        };
        self.for_nothing = runs_at(at).err();
        self.for_nothing.is_none()
    }

    /// Whether output of the call was shown.
    pub fn wrote(&self) -> bool {
        self.wrote
    }

    /// What the call came to, `remote` being what `run` made of it and `shown` whether output
    /// was shown before it did not run there.
    pub fn verdict(self, remote: Remote, shown: bool) -> Verdict {
        // Made once more, it would come to the same.
        if let Some(why) = &self.for_nothing {
            if over_without_a_result(&remote, super::super::stopped_by_signal()) {
                return Verdict::Here(why.clone(), self.wrote);
            }
        }
        match remote {
            Remote::Doubted(0, ..) => self.taken(),
            Remote::Stopped | Remote::OutOfCredits | Remote::Doubted(..) => {
                Verdict::AsRun(remote, shown)
            }
            Remote::NotAsked(why) => Verdict::Here(why, shown),
            // A call that passes its deadline while the executables come back ends 75: the run
            // was over, and the call made again is only bytes.
            Remote::Here(declined) if self.cut || self.began => Verdict::Again(declined.reason),
            Remote::Here(declined) => Verdict::Here(declined.reason, shown),
            Remote::Broken(how) => {
                // The line may run here after this: "ended without a result" is said where nothing does.
                Verdict::Again(format!("the remote run gave no result ({how})"))
            }
            Remote::Ran(0, _, _) => self.taken(),
            Remote::Ran(status, said, receipt) => Verdict::Failed(status, said, receipt),
        }
    }

    /// What a build that ended with 0 brought back.
    fn taken(self) -> Verdict {
        let wrote = self.wrote;
        // No `take` at all: a service that does not know take-back, or one that voided the run.
        let Some(take) = self
            .result
            .as_ref()
            .and_then(|frame| frame.get("take"))
            .filter(|take| take.is_object())
        else {
            return Verdict::Here(
                "the service sent no test executables back".to_string(),
                wrote,
            );
        };
        if let Some(refused) = take.get("refused") {
            let why = refused
                .as_str()
                .and_then(frames::display_text)
                .unwrap_or_else(|| "it gave no reason".to_string());
            let why = frames::decline_explanation(&why);
            return Verdict::Here(
                format!("the service did not send the test executables back: {why}"),
                wrote,
            );
        }
        match self.trouble {
            Some(Failure::Stream(why)) => return Verdict::Again(why),
            Some(Failure::Disk(why)) => return Verdict::Here(why, wrote),
            None => {}
        }
        let named = take.get("executables").and_then(Value::as_u64);
        if named != Some(self.executables.len() as u64) {
            return Verdict::Again(format!(
                "{} test executables came, and the service named {}",
                self.executables.len(),
                named.map_or_else(|| "no number".to_string(), |count| count.to_string())
            ));
        }
        let Some(tree_at) = take
            .get("tree_at")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
        else {
            return Verdict::Here(
                "the service did not say where it built the tests".to_string(),
                wrote,
            );
        };
        Verdict::Run(Taken {
            tree_at: PathBuf::from(tree_at),
            built: self
                .result
                .as_ref()
                .and_then(|frame| frame.get("seconds"))
                .and_then(Value::as_f64),
            executables: self.executables,
            shown: wrote,
        })
    }

    /// Keep the first thing that went wrong.
    fn trouble(&mut self, failure: Failure) {
        if self.trouble.is_none() {
            self.trouble = Some(failure);
        }
    }

    /// The executable whose frames were coming, if one was, is let go of: nothing waits on
    /// its bytes any more once what is returned is finished or dropped.
    fn close_open(&mut self) -> Option<Open> {
        let open = self.open.take()?;
        self.done += open.arrived;
        Some(open)
    }

    /// An `artifact` frame: an executable begins, or is here already.
    fn begin(&mut self, frame: &Value) {
        self.began = true;
        if let Some(open) = self.close_open() {
            self.trouble(Failure::Stream(format!(
                "the service began another executable before the end of {}",
                open.announced.name
            )));
        }
        let announced = match Announced::read(frame) {
            Ok(announced) => announced,
            Err(why) => {
                self.trouble(Failure::Stream(why));
                return;
            }
        };
        if let Some(why) = self.twice(&announced) {
            self.trouble(Failure::Stream(why));
            return;
        }
        self.begun
            .push((announced.name.clone(), announced.path.clone()));
        let incoming = if announced.same {
            None
        } else {
            // The service is told what the decoder has taken of this executable, on top of
            // what was done with before it.
            let (before, acknowledger) = (self.done, self.acknowledger.clone());
            let begun = Incoming::begin(
                &self.dir,
                &announced.name,
                announced.bytes,
                &announced.sha256,
                Arc::new(move |of_this: u64| acknowledger.taken(before + of_this)),
            );
            match begun {
                Ok(incoming) => Some(incoming),
                Err(failure) => {
                    self.trouble(failure);
                    None
                }
            }
        };
        self.open = Some(Open {
            announced,
            incoming,
            arrived: 0,
        });
    }

    /// Why `announced` is not begun, when the call began an executable of its name or its path
    /// before. Put in place, the second would take the first's place and run twice, and the
    /// first would never run: a run could end well with tests that never ran. Which of the two
    /// the name stands for cannot be known, so the one that came is removed too. Names that
    /// differ only in case are one name: where the folder's file system folds case they are one
    /// file, and cargo's names never differ so.
    fn twice(&mut self, announced: &Announced) -> Option<String> {
        let before: Vec<String> = self
            .begun
            .iter()
            .filter(|(name, path)| {
                name.eq_ignore_ascii_case(&announced.name) || *path == announced.path
            })
            .map(|(name, _)| name.clone())
            .collect();
        let first = before.first()?;
        let same_but_case = before
            .iter()
            .find(|name| name.eq_ignore_ascii_case(&announced.name));
        let why = if before.contains(&announced.name) {
            format!("the service named {} twice in one call", announced.name)
        } else if let Some(same) = same_but_case {
            format!(
                "the service named {same} and {} in one call: one name twice where case is \
                 not told apart",
                announced.name
            )
        } else {
            format!(
                "the service named one path twice in one call, for {first} and for {}",
                announced.name
            )
        };
        for name in &before {
            store::forget(&self.dir, name);
        }
        self.executables
            .retain(|executable| !before.contains(&executable.name));
        Some(why)
    }

    /// A piece of the executable that is coming.
    fn data(&mut self, piece: Vec<u8>) {
        let bytes = piece.len() as u64;
        let why = match self.open.as_mut() {
            Some(Open {
                incoming: Some(incoming),
                arrived,
                ..
            }) => {
                // Said to be taken once its decoder has it, not here.
                *arrived += bytes;
                incoming.push(piece);
                return;
            }
            Some(open) if open.announced.same => Some(format!(
                "the service sent bytes of {}, which it said is here already",
                open.announced.name
            )),
            // One that could not be begun: why was said then.
            Some(_) => None,
            None => Some("the service sent bytes of no executable".to_string()),
        };
        // Nothing takes these bytes: they are let go, and the service is told so at once,
        // that it does not wait for a word on them.
        self.done += bytes;
        self.acknowledger.taken(self.done);
        if let Some(why) = why {
            self.trouble(Failure::Stream(why));
        }
    }

    /// An `artifact_end` frame: the executable is put in place when it came whole.
    fn end(&mut self, frame: &Value) {
        let Some(Open {
            announced,
            incoming,
            ..
        }) = self.close_open()
        else {
            self.trouble(Failure::Stream(
                "the service ended an executable it had not begun".to_string(),
            ));
            return;
        };
        let name = announced.name.clone();
        if frame.get("path").and_then(Value::as_str) != Some(announced.path.as_str()) {
            self.trouble(Failure::Stream(format!(
                "the service ended another executable than {name}"
            )));
            return;
        }
        // The service could not send all of it: what came is thrown away.
        if let Some(error) = frame.get("error") {
            let why = error
                .as_str()
                .and_then(frames::display_text)
                .unwrap_or_else(|| "it gave no reason".to_string());
            self.trouble(Failure::Stream(format!(
                "the service could not send {name} whole: {why}"
            )));
            return;
        }
        match incoming {
            Some(incoming) => match incoming.finish() {
                Ok(_) => {
                    store::remember(&self.dir, &name, &announced.sha256);
                    self.executables.push(announced.executable());
                }
                Err(failure) => self.trouble(failure),
            },
            None if announced.same => {
                let here = self.have.get(&name) == Some(&announced.sha256)
                    && store::is_here(&self.dir, &name);
                if here {
                    self.executables.push(announced.executable());
                } else {
                    self.trouble(Failure::Stream(format!(
                        "the service said {name} is here already, and it is not"
                    )));
                }
            }
            // One that could not be begun: why was said then.
            None => {}
        }
    }
}

/// Whether a call that nobody had a use for any more ended as `remote` for that: stopped, or over
/// without a result. A person's own stop, `by_signal`, is theirs, and a result that came all the
/// same is read as any other.
fn over_without_a_result(remote: &Remote, by_signal: bool) -> bool {
    match remote {
        Remote::Stopped => !by_signal,
        Remote::Here(_) | Remote::Broken(_) => true,
        _ => false,
    }
}

impl TakeBack for Taking<'_> {
    fn prepare(&mut self, answer: &mut Value) -> Result<(), String> {
        if !kinds_allowed(answer).contains(&KIND) {
            return Err("take-back is not on for this account".to_string());
        }
        super::ask_in(answer, &self.request());
        Ok(())
    }

    fn request(&self) -> Value {
        // `ack`: this client says what it takes of the executables as it takes it, and the
        // service sends them to no client that does not.
        let mut take = json!({
            "kind": KIND,
            "host": {"triple": self.host.triple, "glibc": self.host.glibc},
            "ack": 1,
        });
        if !self.have.is_empty() {
            take["have"] = json!(self.have);
        }
        take
    }

    fn receive(&mut self, event: Event) -> bool {
        match event {
            Event::TreeAt(path) => return self.told(&path),
            Event::Artifact(frame) => match frame.get("type").and_then(Value::as_str) {
                Some("artifact") => self.begin(&frame),
                Some("artifact_end") => {
                    // One that is here already sent no byte, and nothing is said for it.
                    let came = self.open.as_ref().is_some_and(|open| !open.announced.same);
                    self.end(&frame);
                    // Its writer is done with, whatever became of the file: all that came for
                    // it is taken, and the service is told so once more at its end.
                    if came {
                        self.acknowledger.taken_at_end(self.done);
                    }
                }
                _ => {}
            },
            Event::ArtifactData(piece) => self.data(piece),
            _ => {}
        }
        true
    }

    fn acknowledged(&self) -> Acknowledged {
        self.acknowledged.clone()
    }

    fn ended(&mut self, outcome: &Result<Driven, NoResult>, wrote: bool) {
        self.wrote = wrote;
        // What came of an executable whose end did not is removed with it.
        if let Some(open) = self.close_open() {
            self.trouble(Failure::Stream(format!(
                "the stream ended before the end of {}",
                open.announced.name
            )));
        }
        match outcome {
            Ok(driven) => self.result = Some(driven.frame.clone()),
            Err(failure) => self.cut = !failure.stopped && failure.ended.is_some(),
        }
    }
}

/// The kinds of file the account may take back, as the API's answer for the check tool lists
/// them: `take` beside the stream's `request`, never in it (`{"stream": {"url": ..., "token":
/// ..., "request": {...}, "take": ["cargo-test-executables"]}}`). The API says it only for a
/// `cargo test` line, which is why the call is made with the line the service is to run.
fn kinds_allowed(answer: &Value) -> Vec<&str> {
    answer
        .pointer("/stream/take")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// What an `artifact` frame says of the executable it names. Fields it does not know are no
/// concern of this client's.
struct Announced {
    name: String,
    path: String,
    package: String,
    bytes: u64,
    sha256: String,
    /// Here already: no byte of it follows.
    same: bool,
}

impl Announced {
    fn read(frame: &Value) -> Result<Self, String> {
        let text = |key: &str| frame.get(key).and_then(Value::as_str);
        let name = text("name")
            .filter(|name| store::plain_name(name))
            .ok_or("the service named an executable whose name is no plain file name")?;
        let path = text("path")
            .filter(|path| !path.is_empty())
            .ok_or_else(|| format!("the service gave no path for {name}"))?;
        let package = text("package")
            .filter(|package| in_checkout(package))
            .ok_or_else(|| format!("the service put {name} in a package outside the checkout"))?;
        let bytes = frame
            .get("bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("the service did not say how large {name} is"))?;
        let sha256 = text("sha256")
            .filter(|sha256| store::is_sha256(sha256))
            .ok_or_else(|| format!("the service gave no sha256 for {name}"))?;
        let same = frame.get("same").and_then(Value::as_bool) == Some(true);
        if !same && text("encoding") != Some("zstd") {
            return Err(format!(
                "the service sent {name} in a form this client does not read"
            ));
        }
        Ok(Self {
            name: name.to_string(),
            path: path.to_string(),
            package: package.to_string(),
            bytes,
            sha256: sha256.to_string(),
            same,
        })
    }

    fn executable(&self) -> Executable {
        Executable {
            name: self.name.clone(),
            package: self.package.clone(),
        }
    }
}

/// Whether `package` names a folder in the checkout: `""` for its root, else plain names only.
fn in_checkout(package: &str) -> bool {
    Path::new(package)
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::super::super::Declined;
    use super::*;
    use futures::FutureExt;
    use sha2::{Digest, Sha256};

    fn host() -> Host {
        Host {
            triple: "x86_64-unknown-linux-gnu".to_string(),
            glibc: "2.39".to_string(),
        }
    }

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn packed(bytes: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(bytes, ruzstd::encoding::CompressionLevel::Fastest)
    }

    fn artifact(name: &str, file: &[u8], sha256: &str) -> Event {
        Event::Artifact(json!({"type": "artifact", "take": true,
            "path": format!("target/debug/deps/{name}"), "name": name, "package": "crates/api",
            "target": "api", "kind": "lib", "bytes": file.len(), "sha256": sha256,
            "encoding": "zstd"}))
    }

    fn end(name: &str) -> Event {
        Event::Artifact(json!({"type": "artifact_end",
            "path": format!("target/debug/deps/{name}"), "compressed": 1}))
    }

    /// The result frame of a call whose `take` is `take`.
    fn result(take: Value) -> Result<Driven, NoResult> {
        Ok(Driven {
            frame: json!({"type": "result", "ran": true, "exit": 0, "seconds": 41.0, "take": take}),
            joined_call: None,
        })
    }

    fn took(executables: usize) -> Value {
        json!({"tree_at": "/srv/at/f/tree",
            "host": {"triple": "x86_64-unknown-linux-gnu", "glibc": "2.41"},
            "executables": executables, "bytes": 20, "sent": 18, "seconds": 0.5})
    }

    fn ran() -> Remote {
        Remote::Ran(0, "[ran remotely: 41.0 s]".to_string(), None)
    }

    fn cut() -> NoResult {
        NoResult {
            reason: "the connection ended before a result".to_string(),
            ended: Some(
                "the stream was cut 3 s into the call, with no closing exchange".to_string(),
            ),
            not_joined: None,
            stopped: false,
        }
    }

    fn taking(dir: &tempfile::TempDir) -> Taking<'static> {
        Taking::new(host(), BTreeMap::new(), dir.path().to_path_buf())
    }

    #[test]
    fn the_hello_names_the_kind_this_machine_and_what_is_here() {
        let dir = tempfile::tempdir().unwrap();
        // It says, too, that this client acknowledges what it takes: the service sends the
        // executables only to a client that does.
        assert_eq!(
            taking(&dir).request(),
            json!({"kind": KIND, "host": {"triple": "x86_64-unknown-linux-gnu", "glibc": "2.39"},
                "ack": 1})
        );
        let have = BTreeMap::from([("api-1".to_string(), "ab".repeat(32))]);
        let with = Taking::new(host(), have, dir.path().to_path_buf());
        assert_eq!(with.request()["have"], json!({"api-1": "ab".repeat(32)}));
        // This machine, as it is.
        let here = Host::here().unwrap();
        assert_eq!(
            here.triple,
            format!("{}-unknown-linux-gnu", std::env::consts::ARCH)
        );
        let (major, minor) = here.glibc.split_once('.').expect("a version");
        assert_eq!(major, "2", "{}", here.glibc);
        assert!(
            minor.chars().all(|c| c.is_ascii_digit() || c == '.'),
            "{}",
            here.glibc
        );
    }

    #[test]
    fn this_machine_is_said_only_in_the_form_the_service_compares() {
        assert_eq!(
            Host::checked("x86_64-unknown-linux-gnu", "2.39"),
            Ok(host())
        );
        assert!(Host::checked("aarch64-unknown-linux-gnu", "2.39.9000").is_ok());
        let long = "x".repeat(65);
        for (triple, glibc) in [
            ("x86_64-unknown-linux-gnu", ""),
            ("x86_64-unknown-linux-gnu", "2.39-dev"),
            ("x86_64-unknown-linux-gnu", "glibc 2.39"),
            ("x86_64-unknown-linux-gnu", "2.x"),
            ("x86_64-unknown-linux-gnu", "2.39.1.2.3"),
            ("", "2.39"),
            ("x86 64", "2.39"),
            ("-x86_64", "2.39"),
            (long.as_str(), "2.39"),
        ] {
            assert!(
                Host::checked(triple, glibc).is_err(),
                "{triple:?} {glibc:?}"
            );
        }
    }

    #[test]
    fn the_account_must_list_the_kind_before_the_service_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let mut taking = taking(&dir);
        let answer = |take: Option<Value>| {
            let mut answer = json!({"call": {"id": "c"}, "stream": {"url": "wss://x", "token": "t",
                "request": {"id": "c", "command": "cargo test"}}});
            if let Some(take) = take {
                answer["stream"]["take"] = take;
            }
            answer
        };
        let mut without = answer(None);
        assert_eq!(
            taking.prepare(&mut without),
            Err("take-back is not on for this account".to_string())
        );
        assert!(without.pointer("/stream/request/take").is_none());
        let mut other = answer(Some(json!(["another-kind"])));
        assert!(taking.prepare(&mut other).is_err());
        let mut with = answer(Some(json!([KIND])));
        assert_eq!(taking.prepare(&mut with), Ok(()));
        assert_eq!(with["stream"]["request"]["take"], taking.request());
        // Only beside the stream's request: at the answer's top level, or in the request, it is
        // not the API's word.
        let mut top = answer(None);
        top["take"] = json!([KIND]);
        assert!(taking.prepare(&mut top).is_err());
        let mut inside = answer(None);
        inside["stream"]["request"]["take"] = json!([KIND]);
        assert!(taking.prepare(&mut inside).is_err());
        // What goes into the request always says the host, and is never null.
        let asked = &with["stream"]["request"]["take"];
        assert!(asked["host"]["triple"].is_string() && asked["host"]["glibc"].is_string());
    }

    /// The service says where it builds before it compiles. Where what it builds there could not
    /// run here the call is of no use from then on, and however it ends without a result, it is
    /// not made once more. A result that came all the same is read as any other.
    #[test]
    fn a_call_ends_at_a_path_what_is_built_could_not_run_at() {
        let dir = tempfile::tempdir().unwrap();
        let asked = std::sync::Mutex::new(Vec::new());
        let runs_at = |at: &Path| {
            asked.lock().unwrap().push(at.display().to_string());
            match at.starts_with("/srv/bad") {
                true => Err("nothing runs there".to_string()),
                false => Ok(()),
            }
        };
        let told = |path: &str| Event::TreeAt(path.to_string());
        let mut good = taking(&dir).stopped_unless(&runs_at);
        assert!(good.receive(Event::Heartbeat));
        assert!(good.receive(told("/srv/good/tree")));
        // No path of a folder: as if nothing had been said.
        for odd in ["", ".", "srv/bad/tree"] {
            assert!(good.receive(told(odd)), "{odd:?}");
        }
        assert_eq!(good.verdict(Remote::Stopped, false), {
            Verdict::AsRun(Remote::Stopped, false)
        });
        assert_eq!(*asked.lock().unwrap(), ["/srv/good/tree"]);
        // A line whose tests are not to run asks nothing.
        assert!(taking(&dir).receive(told("/srv/bad/tree")));
        let bad = || {
            let mut bad = taking(&dir).stopped_unless(&runs_at);
            assert!(!bad.receive(told("/srv/bad/tree")));
            bad
        };
        for ended in [
            Remote::Stopped,
            Remote::Here(Declined::for_now("the machine was busy")),
            Remote::Broken("the stream was cut".to_string()),
        ] {
            assert_eq!(
                bad().verdict(ended, false),
                Verdict::Here("nothing runs there".to_string(), false)
            );
        }
        // Output that was shown before it is said to have been.
        let mut shown = bad();
        shown.ended(&Err(cut()), true);
        assert_eq!(
            shown.verdict(Remote::Stopped, false),
            Verdict::Here("nothing runs there".to_string(), true)
        );
        // Cargo's own failure there is the line's result, and a build that was over before the
        // word to stop reached it brought its executables back.
        let failed = Remote::Ran(101, "[ran remotely: 1.0 s]".to_string(), None);
        assert_eq!(
            bad().verdict(failed, false),
            Verdict::Failed(101, "[ran remotely: 1.0 s]".to_string(), None)
        );
        let mut over = bad();
        over.ended(&result(took(0)), false);
        assert!(matches!(over.verdict(ran(), false), Verdict::Run(_)));
        assert_eq!(
            bad().verdict(Remote::OutOfCredits, false),
            Verdict::AsRun(Remote::OutOfCredits, false)
        );
        // Ctrl-C at that very moment ends `run`, and nothing is run here for it.
        assert!(over_without_a_result(&Remote::Stopped, false));
        assert!(!over_without_a_result(&Remote::Stopped, true));
    }

    #[test]
    fn executables_that_came_whole_or_were_here_already_run_in_cargos_order() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (
            b"#!/bin/sh\necho one\n".to_vec(),
            b"#!/bin/sh\necho two\n".to_vec(),
        );
        std::fs::write(dir.path().join("api-2"), &two).unwrap();
        let have = BTreeMap::from([("api-2".to_string(), sha(&two))]);
        let mut taking = Taking::new(host(), have, dir.path().to_path_buf());
        let stream = packed(&one);
        let (first, rest) = stream.split_at(stream.len() / 2);
        for event in [
            Event::Heartbeat,
            artifact("api-1", &one, &sha(&one)),
            Event::ArtifactData(first.to_vec()),
            Event::Notice("the connection to the remote run broke; joining the run again".into()),
            Event::ArtifactData(rest.to_vec()),
            end("api-1"),
            Event::Artifact(json!({"type": "artifact", "take": true,
                "path": "target/debug/deps/api-2", "name": "api-2", "package": "",
                "target": "api", "kind": "test", "bytes": two.len(), "sha256": sha(&two),
                "same": true})),
            end("api-2"),
        ] {
            taking.receive(event);
        }
        taking.ended(&result(took(2)), true);
        assert_eq!(
            taking.verdict(ran(), false),
            Verdict::Run(Taken {
                executables: vec![
                    Executable {
                        name: "api-1".to_string(),
                        package: "crates/api".to_string()
                    },
                    Executable {
                        name: "api-2".to_string(),
                        package: String::new()
                    },
                ],
                tree_at: PathBuf::from("/srv/at/f/tree"),
                built: Some(41.0),
                shown: true,
            })
        );
        assert_eq!(std::fs::read(dir.path().join("api-1")).unwrap(), one);
    }

    #[test]
    fn a_cut_stream_or_a_file_that_did_not_come_whole_is_asked_for_again() {
        let file = b"#!/bin/sh\necho one\n".to_vec();
        let stream = packed(&file);
        // Cut in the middle of a file: what came of it is removed.
        let dir = tempfile::tempdir().unwrap();
        let mut cut_short = taking(&dir);
        cut_short.receive(artifact("api-1", &file, &sha(&file)));
        cut_short.receive(Event::ArtifactData(stream[..3].to_vec()));
        cut_short.ended(&Err(cut()), true);
        assert!(!dir.path().join("api-1.part").exists());
        assert!(matches!(
            cut_short.verdict(Remote::Broken("cut".to_string()), false),
            Verdict::Again(_)
        ));
        // Cut before any output: the decline it comes to is asked again too.
        let mut early = taking(&dir);
        early.ended(&Err(cut()), false);
        assert!(matches!(
            early.verdict(Remote::Here(Declined::for_now("gone")), false),
            Verdict::Again(_)
        ));
        // The call passed its deadline while the executables came back: it ends 75, and the call
        // is made again, where a 75 before any of them runs the line here.
        let mut late = taking(&dir);
        late.receive(artifact("api-1", &file, &sha(&file)));
        late.receive(Event::ArtifactData(stream[..3].to_vec()));
        late.ended(
            &Ok(Driven {
                frame: json!({"type": "result", "ran": false, "exit": 75,
                    "refused": "the call passed its deadline"}),
                joined_call: None,
            }),
            false,
        );
        assert!(!dir.path().join("api-1.part").exists());
        let deadline = || Remote::Here(Declined::for_now("the call passed its deadline"));
        assert!(matches!(late.verdict(deadline(), false), Verdict::Again(_)));
        assert!(matches!(
            taking(&dir).verdict(deadline(), false),
            Verdict::Here(_, false)
        ));
        // Another sha256 than the service named.
        let mut wrong = taking(&dir);
        for event in [
            artifact("api-1", &file, &sha(b"another")),
            Event::ArtifactData(stream.clone()),
            end("api-1"),
        ] {
            wrong.receive(event);
        }
        wrong.ended(&result(took(1)), true);
        match wrong.verdict(ran(), false) {
            Verdict::Again(why) => assert!(why.contains("api-1"), "{why}"),
            other => panic!("{other:?}"),
        }
        // Fewer than the service counted.
        let mut fewer = taking(&dir);
        fewer.ended(&result(took(1)), true);
        assert!(matches!(fewer.verdict(ran(), false), Verdict::Again(_)));
        // The end of another file, bytes of none, a file said to be here that is not, a name or
        // a package that is not plain, and a file whose end never came.
        let odd = |field: &str, value: Value| {
            let Event::Artifact(mut frame) = artifact("api-1", &file, &sha(&file)) else {
                unreachable!()
            };
            frame[field] = value;
            Event::Artifact(frame)
        };
        for events in [
            vec![
                artifact("api-1", &file, &sha(&file)),
                Event::ArtifactData(stream.clone()),
                end("api-9"),
            ],
            vec![Event::ArtifactData(vec![1, 2, 3])],
            vec![odd("same", json!(true)), end("api-1")],
            vec![odd("name", json!("../api-1"))],
            vec![odd("package", json!("../elsewhere"))],
            vec![odd("package", json!("/srv/crates/api"))],
            vec![
                artifact("api-1", &file, &sha(&file)),
                Event::ArtifactData(stream.clone()),
            ],
            // The service's zstd failed part-way: what came is thrown away, whole as it looks.
            vec![
                artifact("api-1", &file, &sha(&file)),
                Event::ArtifactData(stream.clone()),
                failed_end("api-1"),
            ],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut taking = taking(&dir);
            for event in events.clone() {
                taking.receive(event);
            }
            taking.ended(&result(took(1)), true);
            let verdict = taking.verdict(ran(), false);
            assert!(
                matches!(verdict, Verdict::Again(_)),
                "{events:?}: {verdict:?}"
            );
            assert!(!dir.path().join("api-1.part").exists(), "{events:?}");
            assert!(!dir.path().join("api-1").exists(), "{events:?}");
        }
    }

    /// One name, or one path, for two executables of a call: put in place, the second would take
    /// the first's place and run twice, and the first would never run.
    #[test]
    fn an_executable_named_twice_in_one_call_is_no_transfer() {
        let (one, two) = (
            b"#!/bin/sh\nexit 1\n".to_vec(),
            b"#!/bin/sh\nexit 0\n".to_vec(),
        );
        let whole = |name: &str, path: &str, file: &[u8]| {
            let Event::Artifact(mut begin) = artifact(name, file, &sha(file)) else {
                unreachable!()
            };
            begin["path"] = json!(path);
            vec![
                Event::Artifact(begin),
                Event::ArtifactData(packed(file)),
                Event::Artifact(json!({"type": "artifact_end", "path": path, "compressed": 1})),
            ]
        };
        for (first, second) in [
            // The same name and path, the same name at another path, another name at the same
            // path.
            (
                ("api-1", "target/debug/deps/api-1"),
                ("api-1", "target/debug/deps/api-1"),
            ),
            (
                ("api-1", "target/debug/deps/api-1"),
                ("api-1", "target/release/deps/api-1"),
            ),
            (
                ("api-1", "target/debug/deps/api-1"),
                ("api-2", "target/debug/deps/api-1"),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut taking = taking(&dir);
            let events = [
                whole(first.0, first.1, &one),
                whole(second.0, second.1, &two),
            ]
            .concat();
            for event in events {
                taking.receive(event);
            }
            taking.ended(&result(took(2)), true);
            match taking.verdict(ran(), false) {
                Verdict::Again(why) => assert!(why.contains("twice"), "{second:?}: {why}"),
                other => panic!("{second:?}: {other:?}"),
            }
            // Neither is kept: which of the two the name stands for cannot be known.
            for name in ["api-1", "api-1.part", "api-2", "api-2.part"] {
                assert!(!dir.path().join(name).exists(), "{second:?}: {name}");
            }
        }
    }

    /// Two names that differ only in case are one file where the folder's file system folds
    /// case (a casefolded ext4 folder, a CIFS or a Windows drive under WSL): the second would
    /// take the first's place as one name twice does. Cargo's names never differ so, the hash
    /// in each being another, so a call that names two so is one that names one twice.
    #[test]
    fn two_names_that_differ_only_in_case_are_one_name_twice() {
        let (one, two) = (
            b"#!/bin/sh\nexit 1\n".to_vec(),
            b"#!/bin/sh\nexit 0\n".to_vec(),
        );
        let dir = tempfile::tempdir().unwrap();
        let mut taking = taking(&dir);
        for (name, file) in [("api-1", &one), ("API-1", &two)] {
            taking.receive(artifact(name, file, &sha(file)));
            taking.receive(Event::ArtifactData(packed(file)));
            taking.receive(end(name));
        }
        taking.ended(&result(took(2)), true);
        match taking.verdict(ran(), false) {
            Verdict::Again(why) => assert!(why.contains("twice"), "{why}"),
            other => panic!("{other:?}"),
        }
        for name in ["api-1", "api-1.part", "API-1", "API-1.part"] {
            assert!(!dir.path().join(name).exists(), "{name}");
        }
    }

    /// What the call said it has taken since this was last asked: each count, and whether it
    /// was said at the end of an executable.
    fn said(taking: &Taking) -> Vec<(u64, bool)> {
        let acknowledged = taking.acknowledged();
        std::iter::from_fn(|| acknowledged.next().now_or_never().flatten()).collect()
    }

    /// The count is of the call: it grows as the decoder of each executable takes its pieces,
    /// the second executable's goes on from the first's, and it is said once more at the end
    /// of each.
    #[test]
    fn what_was_taken_is_said_as_it_is_taken_and_at_the_end_of_each_executable() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (
            b"#!/bin/sh\necho one\n".to_vec(),
            b"#!/bin/sh\necho two\n".to_vec(),
        );
        let (first, second) = (packed(&one), packed(&two));
        let (head, tail) = first.split_at(first.len() / 2);
        let mut taking = taking(&dir);
        assert!(said(&taking).is_empty());
        taking.receive(artifact("api-1", &one, &sha(&one)));
        taking.receive(Event::ArtifactData(head.to_vec()));
        taking.receive(Event::ArtifactData(tail.to_vec()));
        // Nothing is said of what the service says besides.
        taking.receive(Event::Heartbeat);
        taking.receive(end("api-1"));
        let (half, whole) = (head.len() as u64, first.len() as u64);
        assert_eq!(
            said(&taking),
            [(half, false), (whole, false), (whole, true)]
        );
        taking.receive(artifact("api-2", &two, &sha(&two)));
        taking.receive(Event::ArtifactData(second.clone()));
        taking.receive(end("api-2"));
        let all = whole + second.len() as u64;
        assert_eq!(said(&taking), [(all, false), (all, true)]);
        taking.ended(&result(took(2)), true);
        assert!(matches!(taking.verdict(ran(), false), Verdict::Run(_)));
        // The call made once more is another one, and counts from nothing.
        let mut again = self::taking(&dir);
        again.receive(artifact("api-1", &one, &sha(&one)));
        again.receive(Event::ArtifactData(first.clone()));
        again.receive(end("api-1"));
        assert_eq!(said(&again), [(whole, false), (whole, true)]);
    }

    /// An executable that is here already sends no byte, and nothing is said for it. Bytes
    /// nothing takes (of an executable that could not be begun, of none at all, of one whose
    /// decoder ended on them) are let go, and said to be taken all the same: the service is
    /// not to wait for a word on them.
    #[test]
    fn nothing_is_said_for_what_is_here_already_and_what_is_let_go_is_said_too() {
        let dir = tempfile::tempdir().unwrap();
        let file = b"#!/bin/sh\necho two\n".to_vec();
        std::fs::write(dir.path().join("api-2"), &file).unwrap();
        let have = BTreeMap::from([("api-2".to_string(), sha(&file))]);
        let mut here = Taking::new(host(), have, dir.path().to_path_buf());
        let Event::Artifact(mut same) = artifact("api-2", &file, &sha(&file)) else {
            unreachable!()
        };
        same["same"] = json!(true);
        here.receive(Event::Artifact(same));
        here.receive(end("api-2"));
        assert!(said(&here).is_empty());

        // Bytes of no executable.
        let mut none = taking(&dir);
        none.receive(Event::ArtifactData(vec![1, 2, 3]));
        assert_eq!(said(&none), [(3, false)]);

        // An executable this machine cannot write: its bytes go nowhere.
        let mut full = Taking::new(host(), BTreeMap::new(), dir.path().join("no-such-folder"));
        full.receive(artifact("api-1", &file, &sha(&file)));
        full.receive(Event::ArtifactData(vec![0; 40]));
        full.receive(Event::ArtifactData(vec![0; 2]));
        full.receive(end("api-1"));
        assert_eq!(said(&full), [(40, false), (42, false), (42, true)]);

        // A stream its decoder ends on: every byte that came is said by its end, and no more.
        let mut broken = taking(&dir);
        broken.receive(artifact("api-1", &file, &sha(&file)));
        for _ in 0..20 {
            broken.receive(Event::ArtifactData(b"no zstd at all".repeat(1000)));
        }
        broken.receive(end("api-1"));
        let all = 20 * 14_000;
        let said = said(&broken);
        assert!(said.contains(&(all, true)), "{said:?}");
        assert!(said.iter().all(|(taken, _)| *taken <= all), "{said:?}");
    }

    fn failed_end(name: &str) -> Event {
        Event::Artifact(json!({"type": "artifact_end",
            "path": format!("target/debug/deps/{name}"), "compressed": 1,
            "error": "zstd stopped part-way", "unknown": "ignored"}))
    }

    #[test]
    fn a_refusal_a_failed_build_a_stop_and_a_full_disk_end_as_they_should() {
        let dir = tempfile::tempdir().unwrap();
        // The service would not send them back, or stopped part-way and said so: the command
        // runs here after its output, and nothing that came is kept.
        let file = b"#!/bin/sh\n".to_vec();
        let mut refused = taking(&dir);
        for event in [
            artifact("api-1", &file, &sha(&file)),
            Event::ArtifactData(packed(&file)),
            failed_end("api-1"),
        ] {
            refused.receive(event);
        }
        assert!(!dir.path().join("api-1").exists());
        refused.ended(
            &result(
                json!({"refused": "the executables are 5 GiB, over the 4 GiB a call sends",
                "tree_at": "/srv/at/f/tree"}),
            ),
            true,
        );
        match refused.verdict(ran(), false) {
            Verdict::Here(why, shown) => {
                assert!(why.contains("over the 4 GiB a call sends"), "{why}");
                assert!(shown);
            }
            other => panic!("{other:?}"),
        }
        // A service that says nothing of them.
        let mut silent = taking(&dir);
        silent.ended(
            &Ok(Driven {
                frame: json!({"type": "result", "ran": true, "exit": 0}),
                joined_call: None,
            }),
            false,
        );
        assert!(matches!(
            silent.verdict(ran(), false),
            Verdict::Here(_, false)
        ));
        // Declined (another host, the account, the gateway), or no tool takes it.
        let declined = "take-back: this machine builds for x86_64-unknown-linux-gnu glibc 2.41";
        assert_eq!(
            taking(&dir).verdict(Remote::Here(Declined::for_now(declined)), true),
            Verdict::Here(declined.to_string(), true)
        );
        let none = "no hosted tool of this account takes the command";
        assert_eq!(
            taking(&dir).verdict(Remote::NotAsked(none.into()), false),
            Verdict::Here(none.to_string(), false)
        );
        // Cargo failed on the runner: its own exit and line, and nothing runs here.
        assert_eq!(
            taking(&dir).verdict(
                Remote::Ran(101, "[ran remotely: 3.0 s]".into(), None),
                false
            ),
            Verdict::Failed(101, "[ran remotely: 3.0 s]".to_string(), None)
        );
        // One that the runner doubts, with `--remote-only`: the same, as `run` ends it.
        let doubted = || Remote::Doubted(101, "[ran remotely: 3.0 s]".into(), None);
        assert_eq!(
            taking(&dir).verdict(doubted(), true),
            Verdict::AsRun(doubted(), true)
        );
        // A stop and no credits end as `run` ends them.
        assert_eq!(
            taking(&dir).verdict(Remote::Stopped, false),
            Verdict::AsRun(Remote::Stopped, false)
        );
        assert_eq!(
            taking(&dir).verdict(Remote::OutOfCredits, false),
            Verdict::AsRun(Remote::OutOfCredits, false)
        );
        // This machine cannot write the file: asking again would not help.
        let mut full = Taking::new(host(), BTreeMap::new(), dir.path().join("no-such-folder"));
        for event in [
            artifact("api-1", &file, &sha(&file)),
            Event::ArtifactData(packed(&file)),
            end("api-1"),
        ] {
            full.receive(event);
        }
        full.ended(&result(took(1)), true);
        assert!(matches!(full.verdict(ran(), false), Verdict::Here(_, true)));
    }
}
