//! The state files hooks rewrite on every prompt and tool call are replaced
//! whole, by a rename, and never synced to the disk.
//!
//! An fsync waits for the filesystem's journal to commit everything pending
//! on the disk, not only the file. On a machine whose builds and tests keep
//! the disk busy that is seconds, inside hooks their client stops at 5 s and
//! reports as failed. Measured on 2026-12-10 on a shared build host: one
//! fsync of a 300-byte state file took 0.4 to 2.5 s, the prompt hook made
//! three of them, and hooks that ran past a second spent 54% of that time
//! waiting for the journal's commit (`jbd2_log_wait_commit`).
//!
//! The state is a cache: which notices a session was shown, which init gate
//! is up. A rename never leaves a torn file for the next hook to read; a
//! power cut costs a repeated notice at most.

/// The body of the function `signature` opens in `source`.
fn body<'a>(source: &'a str, signature: &str) -> &'a str {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("{signature} is gone: update this test"));
    let rest = &source[start..];
    &rest[..rest.find("\n}\n").expect("the function ends")]
}

#[test]
fn hook_state_files_are_replaced_without_an_fsync() {
    let writers = [
        (
            "hook_handlers/durable_capture.rs",
            include_str!("../src/hook_handlers/durable_capture.rs"),
            "fn write_state_atomically",
        ),
        (
            "hook_handlers/prompt_state.rs",
            include_str!("../src/hook_handlers/prompt_state.rs"),
            "fn write_session_init_state",
        ),
    ];
    for (file, source, signature) in writers {
        let body = body(source, signature);
        assert!(
            body.contains("std::fs::rename("),
            "{file}: {signature} no longer replaces the file whole"
        );
        for sync in ["sync_all", "sync_data", "fsync"] {
            assert!(
                !body.contains(sync),
                "{file}: {signature} syncs the hook's state file ({sync})"
            );
        }
    }
}

/// Review (2026-12-10), finding F: two writers on the prompt hook's path
/// still synced. Opt-in coaching rewrites `coaching-turns.json` with every
/// prompt and every Stop, and the credit holds are rewritten under the lock
/// the prompt hook waits on for the out-of-credits notice: an fsync there
/// holds every hook that waits for that lock.
#[test]
fn the_coaching_turns_and_the_credit_holds_are_replaced_without_an_fsync() {
    let writers = [
        (
            "hook_handlers/coaching_turn.rs",
            include_str!("../src/hook_handlers/coaching_turn.rs"),
            "fn write_atomically",
        ),
        (
            "mcp-client/src/credit_hold.rs",
            include_str!("../../mcp-client/src/credit_hold.rs"),
            "fn write_holds",
        ),
    ];
    for (file, source, signature) in writers {
        let body = body(source, signature);
        assert!(
            body.contains("std::fs::rename("),
            "{file}: {signature} no longer replaces the file whole"
        );
        for sync in ["sync_all", "sync_data", "fsync"] {
            assert!(
                !body.contains(sync),
                "{file}: {signature} syncs the hook's state file ({sync})"
            );
        }
    }
}
