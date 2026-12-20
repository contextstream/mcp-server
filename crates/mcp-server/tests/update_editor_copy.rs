//! A typed `contextstream-mcp update` whose own folder belongs to root asks,
//! on a terminal only, before it uses sudo there, and updates the copy the
//! editor runs (`~/.contextstream/bin`) as this user whatever the answer:
//! then it says which copy it left, its version, and the one command that
//! updates it.
//!
//! Every run is the real binary in a temporary home of its own
//! (`support/release_machine.rs`). The folder of root's is `/`, which the
//! tests only name; they are skipped where the test runs as root.
#![cfg(unix)]

#[path = "support/release_machine.rs"]
mod release_machine;

use release_machine::*;
use std::path::Path;

#[test]
fn a_typed_update_into_a_folder_of_roots_without_a_terminal_never_asks_and_still_updates_the_editors_copy(
) {
    if !root_folder_is_out_of_reach() {
        eprintln!("skipped: runs as root, or / does not belong to root here");
        return;
    }
    let machine = Machine::new();
    let release = machine.release("99.0.0", Checksums::Right);

    // The copy that runs `update` is in a folder of root's (`/`, through
    // CONTEXTSTREAM_INSTALL_DIR). Standard input is a pipe that would say
    // yes to a question.
    let output = output_with_input(
        machine
            .command(Path::new(env!("CARGO_BIN_EXE_contextstream-mcp")), &release)
            .arg("update")
            .env("CONTEXTSTREAM_INSTALL_DIR", "/"),
        b"y\n",
    );
    let text = said(&output);

    assert_eq!(
        output.status.code(),
        Some(mcp_types::config::UPDATE_REFUSED_EXIT_CODE),
        "{text}"
    );
    assert!(!text.contains("[Y/n]"), "asked without a terminal: {text}");
    assert!(
        machine.sudo_calls().is_empty(),
        "sudo was called: {:?}",
        machine.sudo_calls()
    );
    assert!(!Path::new("/contextstream-mcp").exists());
    // The copy the editor runs was updated, and the update says which copy
    // it left behind and the one command that updates it.
    assert_eq!(
        version(&machine.managed),
        format!("{BINARY} 99.0.0"),
        "{text}"
    );
    assert!(
        text.contains(&machine.managed.display().to_string()),
        "{text}"
    );
    assert!(text.contains("did not use sudo"), "{text}");
    assert!(text.contains("update --sudo"), "{text}");
    assert!(
        machine
            .new_binary_calls()
            .iter()
            .any(|call| call.starts_with("update-hooks --scope=global")),
        "{:?}\n{text}",
        machine.new_binary_calls()
    );
}

#[test]
fn a_typed_update_into_a_folder_of_roots_asks_before_using_sudo_on_a_terminal() {
    if !root_folder_is_out_of_reach() {
        eprintln!("skipped: runs as root, or / does not belong to root here");
        return;
    }
    let Some(runner) = terminal_runner() else {
        eprintln!("skipped: no `script` here to give the update a terminal");
        return;
    };
    let this_release = env!("CARGO_BIN_EXE_contextstream-mcp");
    for answer in ["n", "y"] {
        let machine = Machine::new();
        let release = machine.release("99.0.0", Checksums::Right);
        let mut command = machine.command(Path::new(&runner), &release);
        command.env("CONTEXTSTREAM_INSTALL_DIR", "/").args([
            "-q",
            "-e",
            "-c",
            &format!("{} update", quoted(this_release)),
            "/dev/null",
        ]);
        let output = output_with_input(&mut command, format!("{answer}\n").as_bytes());
        let text = said(&output);

        assert!(
            text.contains("Update /contextstream-mcp with sudo? [Y/n]"),
            "answer {answer}: {text}"
        );
        // Whatever the answer, the copy the editor runs is updated, as this
        // user.
        assert_eq!(
            version(&machine.managed),
            format!("{BINARY} 99.0.0"),
            "answer {answer}: {text}"
        );
        let calls = machine.sudo_calls();
        if answer == "n" {
            assert!(calls.is_empty(), "sudo was called: {calls:?}");
            assert_eq!(
                output.status.code(),
                Some(mcp_types::config::UPDATE_REFUSED_EXIT_CODE),
                "{text}"
            );
        } else {
            // The `--sudo` route: root's copy is staged, then moved into
            // place. This test's sudo fails, so nothing is.
            assert!(
                calls
                    .first()
                    .is_some_and(|call| call.starts_with("install -m 755 --")),
                "{calls:?}\n{text}"
            );
            assert!(!output.status.success(), "{text}");
        }
    }
}

#[test]
fn a_typed_update_leaves_the_editor_copy_alone_when_it_cannot_open_the_lock() {
    let machine = Machine::new();
    let release = machine.release("99.0.0", Checksums::Right);
    let before = version(&machine.managed);
    // A directory in place of the file prevents even root from opening it for writing.
    std::fs::create_dir_all(machine.state_dir().join("lock")).unwrap();

    let output = output_of(
        machine
            .command(Path::new(env!("CARGO_BIN_EXE_contextstream-mcp")), &release)
            .arg("update")
            .env(
                "CONTEXTSTREAM_INSTALL_DIR",
                machine.managed.parent().unwrap(),
            ),
    );
    let text = said(&output);
    assert_eq!(version(&machine.managed), before, "{text}");
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("lock"), "{text}");
    assert!(
        text.contains(&machine.managed.display().to_string()),
        "{text}"
    );
    assert!(machine.new_binary_calls().is_empty(), "{text}");
    assert!(machine.sudo_calls().is_empty(), "{text}");
}
