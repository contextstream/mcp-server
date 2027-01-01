//! `contextstream-mcp run --tests-here -- cargo test [cargo's arguments] [-- the tests' arguments]`:
//! the tests are compiled on the hosted runner, and their executables come back and run here,
//! where the services they need are (a database in Docker, say).
//!
//! Only a line that is one `cargo test` is taken ([`line`]). The service is asked to run cargo's
//! part of it with `--no-run --message-format=json-render-diagnostics`, and the hello says what may
//! come back: the kind, this machine's target and C library, and the executables already here with
//! their sha256 ([`taking`]). Cargo's own output prints as it comes, as for any run. Each executable
//! then comes as one zstd stream, decoded in a process of its own ([`decode`]), written to
//! `<checkout>/target/take-back/<name>.part` as it arrives and put in place once it is the file the
//! service named ([`store`]). The folder is always that one, under the checkout's root: a `target`
//! that is a link is followed, and `CARGO_TARGET_DIR` is not read. It is its user's alone, and it
//! ignores itself for git.
//!
//! The service sends the executables no further ahead than one window past what this client says
//! it has taken (`take_ack`), since the gateway between them relays without waiting for the
//! client. A byte is said to be taken once its decoder has it, never when it has only arrived:
//! a slow decoder or a slow disk then holds the service back, and nothing piles up on the way.
//!
//! The sha256 a file is checked against comes on the same stream as the file. It shows that the
//! file came whole and is the one the service named; it does not show what the service built.
//! Taking executables back and running them trusts the service as running its build output
//! anywhere does.
//!
//! The executables run here in the order the service names them, from their package's folder, with
//! the tests' arguments, the line's own variables and `CARGO_MANIFEST_DIR`. An executable carries
//! the path its tree had on the runner; where that is not this checkout, it runs in a user and
//! mount namespace of its own in which the checkout is bound at that path ([`bound`]). The last
//! line names both halves: `[built remotely: 41.0 s; ran here: 12.3 s]`.
//!
//! Every way out that is not "the executables ran here" ends as a command the service declined
//! ends: a line that says why, then the command runs here as typed. Two do not. Cargo failing on
//! the runner ends with cargo's exit, its output shown, and nothing runs here; a library an
//! executable needs that is not installed here ends with 75 and names it, and nothing is compiled
//! here for it. With `--remote-only` nothing is compiled here either way: where the executables
//! that came back cannot run here, a line says why and the command ends with 78.
//!
//! Where the executables could not run at the path they are built at (it is not this checkout, and
//! the kernel does not let this user bind it, say), nothing is built for them: the service says the
//! path before it compiles (`tree_at`), and the call is stopped there. The path is kept from one
//! call to the next ([`store::Store::built_at`]), and the next one is not made. With `--no-run`
//! among cargo's arguments the executables come back all the same and none is run: a line for each
//! says how to start it by hand.

use std::path::Path;
use std::time::Instant;

use mcp_client::frames::{Acknowledged, Event};
use mcp_tools::domains::hosted_tools::{Driven, NoResult};
use serde_json::Value;

use super::{Declined, Remote, RunOptions, Tried};

#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod bound;
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod decode;
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod line;
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod run;
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod store;
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod taking;

/// What [`super::try_remote`] asks of a call that takes the test executables back.
pub(super) trait TakeBack: Send {
    /// Read the API's answer before the stream is opened: why nothing is taken back when the
    /// account may not take this kind, else the answer's request gains the hello's `take`.
    fn prepare(&mut self, answer: &mut Value) -> Result<(), String>;
    /// The hello's `take`: the kind, this machine, and what is here already.
    fn request(&self) -> Value;
    /// What the service sends while the call runs: the files it sends back are written here.
    /// False once the call would bring nothing that can be used: it is stopped then.
    fn receive(&mut self, event: Event) -> bool;
    /// Where the call says how much of those files it has taken, for the service to pace
    /// itself by: every call of the run sends it on (`take_ack`).
    fn acknowledged(&self) -> Acknowledged;
    /// The call is over: its result frame, or why there is none, and whether output was shown.
    fn ended(&mut self, outcome: &Result<Driven, NoResult>, wrote: bool);
}

/// Put the hello's `take` into the request of an API answer, so the hello made from it
/// (`mcp_client::frames::hello`) carries it. A call that comes back for its run gets it too.
pub(super) fn ask_in(answer: &mut Value, take: &Value) {
    if let Some(request) = answer
        .pointer_mut("/stream/request")
        .and_then(Value::as_object_mut)
    {
        request.insert("take".into(), take.clone());
    }
}

/// The process of the test executable running now; 0 while none is.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
static RUNNING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Pass a signal that ends this process on to the test executable running now, if one is. Under
/// cargo, Ctrl-C reaches a test as it reaches cargo; here the signal a caller's timeout sends to
/// this process reaches it too, where cargo would leave it running.
pub(super) fn pass_on(signal: i32) {
    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let running = RUNNING.load(std::sync::atomic::Ordering::SeqCst);
        if let Some(pid) = libc::pid_t::try_from(running).ok().filter(|pid| *pid > 0) {
            // SAFETY: kill takes a process id and a signal number, and no pointer.
            unsafe { libc::kill(pid, signal) };
        }
    }
    #[cfg(not(all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    let _ = signal;
}

/// Run a `cargo test` line with its tests compiled remotely and run here, and return the
/// process's exit status.
pub async fn run_tests_here(tool: Option<String>, command: String, options: RunOptions) -> i32 {
    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        run::tests_here(tool, command, options).await
    }
    #[cfg(not(all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = tool;
        let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
        here_as_typed(
            &command,
            &cwd,
            "take-back runs the tests on Linux on x86_64 or aarch64 with glibc only".to_string(),
            false,
            options,
        )
    }
}

/// When this process was started as one of take-back's helpers, be it and return its exit
/// status: the one that runs a test executable at its bound path (`__bound-exec`), or the one
/// that decodes the zstd stream of a file that comes back (`__zstd-decode`). `main` calls this
/// before anything else.
pub fn helper_if_asked() -> Option<i32> {
    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        bound::main_if_asked().or_else(decode::main_if_asked)
    }
    #[cfg(not(all(
        target_os = "linux",
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        None
    }
}

/// Run the command here as typed, as `run` runs a command the service declined: a line that says
/// why, the same receipt, the same exit, with the local queue wrappers the person named read past
/// as `run` reads them. With `--remote-only` it does not run, and ends as `run` ends it then:
/// without a result where output of the run there was shown (`shown`), and not run otherwise. A
/// take-back refusal is never about the command itself, so nothing is remembered for its routing.
fn here_as_typed(
    command: &str,
    cwd: &Path,
    reason: String,
    shown: bool,
    options: RunOptions,
) -> i32 {
    if options.remote_only {
        let why = super::kept_off(&reason);
        return super::remote_only_end(&match shown {
            true => super::no_result_line(&why),
            false => super::not_run_line(&why),
        });
    }
    super::conclude(
        Tried {
            remote: Remote::Here(Declined::for_now(reason)),
            shown,
            tool: None,
        },
        command.to_string(),
        cwd.to_path_buf(),
        &mcp_client::check_routing::queue_wrappers_in_env(),
        Instant::now(),
        options,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_take_goes_into_the_request_the_hello_is_made_from() {
        let take = json!({"kind": "cargo-test-executables",
            "host": {"triple": "x86_64-unknown-linux-gnu", "glibc": "2.39"}});
        let mut answer = json!({"stream": {"url": "wss://x", "request": {"id": "c"}}});
        ask_in(&mut answer, &take);
        assert_eq!(answer["stream"]["request"]["take"], take);
        // An answer with no request has nowhere to put it: it is left as it is.
        let mut none = json!({"stream": {"url": "wss://x"}});
        ask_in(&mut none, &take);
        assert_eq!(none, json!({"stream": {"url": "wss://x"}}));
    }
}
