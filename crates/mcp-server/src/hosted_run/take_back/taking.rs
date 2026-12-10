//! One call that takes the test executables back: what its hello asks, what comes back, and what
//! the call's outcome comes to.

use std::collections::BTreeMap;
use std::path::PathBuf;

use mcp_client::frames::Event;
use mcp_tools::domains::hosted_tools::{Driven, NoResult};
use serde_json::Value;

use super::super::{Remote, RemoteRunReceipt};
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
        Err("not read yet".to_string())
    }

    /// `triple` and `glibc` when they are what the service compares.
    fn checked(triple: &str, glibc: &str) -> Result<Self, String> {
        let _ = (triple, glibc);
        Err("not checked yet".to_string())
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

/// The executables of a call, all here and verified, in cargo's order.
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
    /// It ends as `run` ends any call that came out so: a stop, no credits.
    AsRun(Remote, bool),
}

/// One call that takes the test executables back.
pub(super) struct Taking {
    host: Host,
    have: BTreeMap<String, String>,
    dir: PathBuf,
}

impl Taking {
    /// A call from this `host`, with `have` in the take-back folder `dir`.
    pub fn new(host: Host, have: BTreeMap<String, String>, dir: PathBuf) -> Self {
        Self { host, have, dir }
    }

    /// What the call came to, `remote` being what `run` made of it.
    pub fn verdict(self, remote: Remote, shown: bool) -> Verdict {
        let _ = (remote, &self.host, &self.have, &self.dir);
        Verdict::Here("not judged yet".to_string(), shown)
    }
}

impl TakeBack for Taking {
    fn prepare(&mut self, answer: &mut Value) -> Result<(), String> {
        let _ = answer;
        Err("not prepared yet".to_string())
    }

    fn request(&self) -> Value {
        Value::Null
    }

    fn receive(&mut self, event: Event) {
        let _ = event;
    }

    fn ended(&mut self, outcome: &Result<Driven, NoResult>, wrote: bool) {
        let _ = (outcome, wrote);
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::Declined;
    use super::*;
    use serde_json::json;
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
            ended: Some("the stream was cut 3 s into the call, with no closing exchange".to_string()),
            not_joined: None,
            stopped: false,
        }
    }

    fn taking(dir: &tempfile::TempDir) -> Taking {
        Taking::new(host(), BTreeMap::new(), dir.path().to_path_buf())
    }

    #[test]
    fn the_hello_names_the_kind_this_machine_and_what_is_here() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            taking(&dir).request(),
            json!({"kind": KIND, "host": {"triple": "x86_64-unknown-linux-gnu", "glibc": "2.39"}})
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
            assert!(Host::checked(triple, glibc).is_err(), "{triple:?} {glibc:?}");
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
        // Read at the answer's top level too, until the API's shape is settled.
        let mut top = answer(None);
        top["take"] = json!([KIND]);
        assert_eq!(taking.prepare(&mut top), Ok(()));
    }

    #[test]
    fn executables_that_came_whole_or_were_here_already_run_in_cargos_order() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (b"#!/bin/sh\necho one\n".to_vec(), b"#!/bin/sh\necho two\n".to_vec());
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
            early.verdict(Remote::Here(Some(Declined::for_now("gone"))), false),
            Verdict::Again(_)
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
            vec![artifact("api-1", &file, &sha(&file)), Event::ArtifactData(stream.clone()), end("api-9")],
            vec![Event::ArtifactData(vec![1, 2, 3])],
            vec![odd("same", json!(true)), end("api-1")],
            vec![odd("name", json!("../api-1"))],
            vec![odd("package", json!("../elsewhere"))],
            vec![odd("package", json!("/srv/crates/api"))],
            vec![artifact("api-1", &file, &sha(&file)), Event::ArtifactData(stream.clone())],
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
            assert!(matches!(verdict, Verdict::Again(_)), "{events:?}: {verdict:?}");
            assert!(!dir.path().join("api-1.part").exists(), "{events:?}");
            assert!(!dir.path().join("api-1").exists(), "{events:?}");
        }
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
            &result(json!({"refused": "the executables are 5 GiB, over the 4 GiB a call sends",
                "tree_at": "/srv/at/f/tree"})),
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
        assert!(matches!(silent.verdict(ran(), false), Verdict::Here(_, false)));
        // Declined (another host, the account, the gateway), or no tool takes it.
        let declined = "take-back: this machine builds for x86_64-unknown-linux-gnu glibc 2.41";
        assert_eq!(
            taking(&dir).verdict(Remote::Here(Some(Declined::for_now(declined))), true),
            Verdict::Here(declined.to_string(), true)
        );
        assert!(matches!(
            taking(&dir).verdict(Remote::Here(None), false),
            Verdict::Here(_, false)
        ));
        // Cargo failed on the runner: its own exit and line, and nothing runs here.
        assert_eq!(
            taking(&dir).verdict(Remote::Ran(101, "[ran remotely: 3.0 s]".into(), None), false),
            Verdict::Failed(101, "[ran remotely: 3.0 s]".to_string(), None)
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
