//! The copy of `contextstream-mcp` the editor runs, `~/.contextstream/bin`,
//! keeps itself current for a person on the hosted connection: a session
//! start or a prompt that copy's hook answers starts, at most once a day and
//! without waiting for it, a background update that installs a newer release
//! as this user, never with sudo, after the release's checksum and the
//! version the binary reports, then refreshes the editors with the new
//! binary. The next session start says once when the copy the shell runs is
//! older.
//!
//! Every run is the real binary in a temporary home of its own
//! (`support/release_machine.rs`).
#![cfg(unix)]

#[path = "support/release_machine.rs"]
mod release_machine;

use release_machine::*;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn a_session_start_updates_the_editors_copy_in_the_background_without_sudo_or_a_terminal() {
    let machine = Machine::new();
    let release = machine.release("99.0.0", Checksums::Right);

    let output = machine.session_start(&machine.managed, &release);
    assert!(output.status.success(), "{}", said(&output));
    let state = machine.wait_for_run(&Value::Null);

    assert_eq!(
        version(&machine.managed),
        format!("{BINARY} 99.0.0"),
        "{state}\n{}",
        machine.log()
    );
    assert_eq!(state["result"], "installed", "{state}");
    assert!(
        machine.sudo_calls().is_empty(),
        "sudo was called: {:?}",
        machine.sudo_calls()
    );
    // What a typed update does after installing, run by the new binary.
    let calls = machine.new_binary_calls();
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("update-hooks --scope=global")),
        "{calls:?}\n{}",
        machine.log()
    );
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("update-rules --scope=global")),
        "{calls:?}\n{}",
        machine.log()
    );
    // Nothing of the download is left beside the binary.
    assert_eq!(machine.bin_files(), vec![BINARY.to_string()]);
}

#[test]
fn the_session_start_does_not_wait_for_the_update() {
    let machine = Machine::new();
    // Checking the downloaded binary takes this release five seconds.
    let release = machine.release_answering_after("99.0.0", Checksums::Right, 5);

    let started = Instant::now();
    let output = machine.session_start(&machine.managed, &release);
    let took = started.elapsed();
    assert!(output.status.success(), "{}", said(&output));
    assert!(
        took < Duration::from_secs(5),
        "the session start took {took:?}: it waited for the update"
    );
    assert_eq!(
        machine.state()["finished_at"],
        Value::Null,
        "{}",
        machine.log()
    );

    let state = machine.wait_for_run(&Value::Null);
    assert_eq!(state["result"], "installed", "{state}\n{}", machine.log());
}

#[test]
fn with_saved_credentials_the_update_migrates_the_global_configs_only() {
    let machine = Machine::new();
    std::fs::write(
        machine.home.join(".contextstream").join("credentials.json"),
        json!({"api_key": "a-made-up-key", "api_url": "http://127.0.0.1:9"}).to_string(),
    )
    .expect("credentials");
    let release = machine.release("99.0.0", Checksums::Right);

    machine.session_start(&machine.managed, &release);
    let state = machine.wait_for_run(&Value::Null);

    assert_eq!(state["result"], "installed", "{state}\n{}", machine.log());
    // It belongs to no folder: never the project scope of the folder a
    // typed update runs in.
    let calls = machine.new_binary_calls();
    assert!(
        calls.contains(&"migrate-remote --scope=global --only-configured".to_string()),
        "{calls:?}\n{}",
        machine.log()
    );
    assert!(
        calls
            .iter()
            .all(|call| !call.contains("--scope=all") && !call.contains("--scope=project")),
        "{calls:?}"
    );
}

#[test]
fn two_sessions_starting_at_once_install_once() {
    let machine = Machine::new();
    let release = machine.release("99.0.0", Checksums::Right);

    // Two editors start a session in the same moment.
    std::thread::scope(|scope| {
        let starts: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| machine.session_start(&machine.managed, &release)))
            .collect();
        for start in starts {
            let output = start.join().expect("session start");
            assert!(output.status.success(), "{}", said(&output));
        }
    });
    let state = machine.wait_for_run(&Value::Null);
    assert_eq!(state["result"], "installed", "{state}\n{}", machine.log());

    // An update that started second found the lock held, or the check made:
    // the release was installed, and the editors refreshed, once.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let calls = machine.new_binary_calls();
        let refreshes = calls
            .iter()
            .filter(|call| call.starts_with("update-hooks"))
            .count();
        assert_eq!(refreshes, 1, "{calls:?}\n{}", machine.log());
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn an_install_whose_refresh_was_stopped_is_refreshed_at_the_next_check() {
    let machine = Machine::new();
    let release = machine.release("99.0.0", Checksums::Right);
    // The last update installed 99.0.0 and was stopped before the editors
    // were refreshed (the machine slept, or the editor that started it
    // closed).
    let installed = std::fs::read_to_string(release.join("v99.0.0").join(release_artifact()))
        .expect("the release");
    std::fs::remove_file(&machine.managed).expect("the copy before");
    script(&machine.managed, &installed);
    std::fs::create_dir_all(machine.state_dir()).expect("state folder");
    let day_ago = now() - 25 * 60 * 60;
    std::fs::write(
        machine.state_dir().join("state.json"),
        json!({
            "checked_at": day_ago,
            "finished_at": 0,
            "result": "installed",
            "detail": "installed v99.0.0",
            "to": "99.0.0",
            "refresh_pending": "99.0.0",
        })
        .to_string(),
    )
    .expect("state");
    std::fs::write(machine.state_dir().join("checked"), day_ago.to_string()).expect("stamp");

    // The next check, a day later, as a hook starts it.
    let output = output_of(
        machine
            .command(Path::new(env!("CARGO_BIN_EXE_contextstream-mcp")), &release)
            .arg("update-helper"),
    );
    assert!(output.status.success(), "{}", said(&output));

    let state = machine.state();
    assert_eq!(state["result"], "up_to_date", "{state}\n{}", machine.log());
    assert!(state.get("refresh_pending").is_none(), "{state}");
    assert!(
        state["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with("refreshed the editors for v99.0.0")),
        "{state}"
    );
    let calls = machine.new_binary_calls();
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("update-hooks --scope=global")),
        "{calls:?}\n{}",
        machine.log()
    );
}

#[test]
fn the_background_update_runs_at_most_once_a_day() {
    let machine = Machine::new();
    let release = machine.release("99.0.0", Checksums::Right);
    machine.session_start(&machine.managed, &release);
    let first = machine.wait_for_run(&Value::Null);
    assert_eq!(version(&machine.managed), format!("{BINARY} 99.0.0"));

    // The same day, with this release back in place and a newer one out:
    // a session start starts no update, and the update itself, run by
    // hand, does nothing either.
    place_this_release(&machine.managed);
    let newer = machine.release("99.0.1", Checksums::Right);
    let stamps = |name: &str| std::fs::read_to_string(machine.state_dir().join(name)).ok();
    let (checked, claimed) = (stamps("checked"), stamps("claimed"));
    assert!(checked.is_some() && claimed.is_some(), "{}", machine.log());

    let output = machine.session_start(&machine.managed, &newer);
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(stamps("claimed"), claimed, "a second update was started");
    let output = output_of(
        machine
            .command(&machine.managed, &newer)
            .arg("update-helper"),
    );
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(stamps("checked"), checked, "{}", machine.log());
    assert_eq!(
        version(&machine.managed),
        format!("{BINARY} {THIS_RELEASE}")
    );

    // A day later it updates again.
    let day_ago = (now() - 25 * 60 * 60).to_string();
    for name in ["checked", "claimed"] {
        std::fs::write(machine.state_dir().join(name), &day_ago).expect("stamp");
    }
    assert_eq!(machine.state(), first, "{}", machine.log());
    let output = machine.session_start(&machine.managed, &newer);
    assert!(output.status.success(), "{}", said(&output));
    let state = machine.wait_for_run(&first);
    assert_eq!(
        version(&machine.managed),
        format!("{BINARY} 99.0.1"),
        "{state}\n{}",
        machine.log()
    );
}

#[test]
fn a_release_whose_checksum_does_not_match_installs_nothing() {
    let machine = Machine::new();
    let release = machine.release("99.0.0", Checksums::Wrong);

    let output = machine.session_start(&machine.managed, &release);
    assert!(output.status.success(), "{}", said(&output));
    let state = machine.wait_for_run(&Value::Null);

    assert_eq!(
        version(&machine.managed),
        format!("{BINARY} {THIS_RELEASE}"),
        "{state}"
    );
    assert_eq!(state["result"], "failed", "{state}");
    assert!(
        state["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("checksum")),
        "{state}"
    );
    assert!(machine.new_binary_calls().is_empty());
    assert_eq!(machine.bin_files(), vec![BINARY.to_string()]);
    assert!(
        machine.sudo_calls().is_empty(),
        "{:?}",
        machine.sudo_calls()
    );
}

#[test]
fn after_an_update_the_next_session_start_says_once_that_the_shells_copy_is_older() {
    let machine = Machine::new();
    // The copy the shell runs: an older release, in a folder of this user's.
    let shell_copy = script(
        &machine.shell_bin.join(BINARY),
        &format!("#!/bin/sh\necho '{BINARY} 1.0.0'\n"),
    );
    let release = machine.release("99.0.0", Checksums::Right);
    machine.session_start(&machine.managed, &release);
    machine.wait_for_run(&Value::Null);
    assert_eq!(version(&machine.managed), format!("{BINARY} 99.0.0"));

    // The next session start (run here by a copy of this release, as the
    // updated copy is a script) tells the person, not the model.
    let this_release = Path::new(env!("CARGO_BIN_EXE_contextstream-mcp"));
    let output = machine.session_start(this_release, &release);
    assert!(output.status.success(), "{}", said(&output));
    let answer: Value = serde_json::from_slice(&output.stdout).expect("JSON answer");
    let message = answer["systemMessage"].as_str().unwrap_or_default();
    assert!(
        message.contains("Your editor now runs contextstream-mcp 99.0.0"),
        "{answer}"
    );
    assert!(
        message.contains(&shell_copy.display().to_string()) && message.contains("1.0.0"),
        "{answer}"
    );
    assert!(message.contains("`contextstream-mcp update`"), "{answer}");
    let context = answer.to_string();
    assert_eq!(
        context.matches("Your editor now runs").count(),
        1,
        "told the model too: {answer}"
    );

    // Once.
    let output = machine.session_start(this_release, &release);
    assert!(
        !said(&output).contains("Your editor now runs"),
        "{}",
        said(&output)
    );
}
