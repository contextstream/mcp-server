# Cold look: `fix/run-queue-wrappers-opt-in` (a4438ab5 red, bd7c0ce7 fix, a79b5802 docs, on c61f220d)

**This file and `review-scratch/` are NOT to be landed.**

**Verdict: READY TO LAND at `3d61f7d3`** (`review/run-queue-wrappers-opt-in`). That is a79b5802 plus one test commit of mine that pins hunt 3. It changes no code: the code is a79b5802's, and a79b5802 alone is also ready.
- **No must-fix.**
- The should-fixes below are for the owner. They do not block landing.
- **Before or with the release, our machines need the variable set.** Until then every `pool-heavy` line runs here again. See the operator runbook at the end.

The author's red commit a4438ab5 is red for the stated reason; I re-ran it.
- At a4438ab5, `pool-heavy sh -c …` was sent remotely without its wrapper: exit 23, `remote-output`.
- At a4438ab5, `program("pool-heavy cargo test -p api")` was `cargo`.

## Must-fix
None.

## Should-fix (not done; for the owner)

1. **The list takes any plain name, including programs that are not queue wrappers.** What is sent is always the line minus exactly one word and its blanks, so nothing but the check after it is ever sent. But a named non-wrapper is dropped from what is sent where that word changes what the line runs. Locally nothing changes: in every case the line runs here exactly as typed.
   - **Measured with the hook, `run` and `run --tool check`** (declined, so it also runs here; `review-scratch/queue_wrapper_parity.rs`, `set_named_entries`):

     | Named | Line | Hook | Sent | Runs here |
     |---|---|---|---|---|
     | `sudo` | `RUSTFLAGS=-Dwarnings sudo cargo test -p api` | handed over | `RUSTFLAGS=-Dwarnings cargo test -p api` | as typed, with `sudo` |
     | `bash` | `bash cargo test -p api` | handed over | `cargo test -p api` | as typed |
     | `xargs` | `xargs cargo test -p api` | handed over | `cargo test -p api` | as typed; exit 123 here, the check's own exit there |
     | `cargo` | `cargo test -p api` | **no longer handed over** (main hands it over) | `--tool`: `test -p api`; `cd sub && cargo …` sends `cd sub && test -p api` | as typed |
     | `timeout` | `timeout 60 cargo test -p api` | no longer handed over | `--tool`: `60 cargo test -p api` | as typed |
     | `timeout` | `timeout cargo test -p api` (no duration) | handed over | `cargo test -p api` | as typed: exit 125 |
     | `env` | `env cargo test -p api` | handed over | `cargo test -p api` | as typed. Harmless: `env` is transparent. `env FOO=1 …` and `env -i …` are not read past. |

   - **What these rows mean for a real run:**
     - `sudo`: a real `sudo` resets the environment, so `RUSTFLAGS` is dropped here but kept there, and the user changes. The test used a recording `sudo` that only notes and execs, so this part is reasoned.
     - `bash`: here, `bash` reads the cargo binary as a script and ends with 126. There, it is a real `cargo test`.
     - `cargo`/`timeout`: for the hook these only narrow routing, because the stripped line no longer matches any hint. They send a non-check only with `--tool` named.
   - **The `sudo` worry in the brief does not happen.** That worry is a `sudo` read past and then run here without it. But a line is never run here stripped: `run_here_timed`, `not_run_here` and every fallback use `command` as typed.
     - The only privilege change is on the hosted runner, which runs the check as its own unprivileged user.
     - The result can still differ from what the line would do here: for example, a test that passes only as root, or a `sudo` that would fail here without a terminal.
   - **Should the list refuse such names? Yes.** Two small, safe rules:
     1. In `check_routing::queue_wrappers`, ignore a fixed set of names that are never queue wrappers:
        ```rust
        /// Never a queue wrapper, whatever the list says: programs this client reads itself, shells
        /// (they read their first word as a script), programs that run as another user, and `xargs`
        /// (it adds its input to the command).
        const NOT_QUEUE_WRAPPERS: &[&str] = &[
            "env", "timeout", "sh", "bash", "dash", "zsh", "ksh", "fish",
            "sudo", "doas", "su", "runuser", "pkexec", "xargs",
        ];
        ```
        Use it as `.filter(|name| !NOT_QUEUE_WRAPPERS.contains(name))`.
     2. A line a tool's hints take as typed is never read past. This covers a check's own program (`cargo`, `npm`, `go`, `uv`) without listing them, and changes nothing for a real wrapper, because no service pattern takes a wrapper.
        - Hook: in `rewrite_routed` and `rewrite_wrapped_command`, try `cache.tool_for(command)` before `cache.tool_for(&matched(command))`.
        - `run`: in `try_remote_inner`, `sent` is `command` when `cache.tool_for(command)` is `Some`.
   - **Tests:**
     - `queue_wrappers(Some("sudo,bash,env,timeout,xargs,queue-slot")) == ["queue-slot"]`.
     - In `command_rewrite::tests`, a `matched` for `queue_wrappers(Some("cargo"))` still hands over `cargo test -p api` as typed.
     - In `run`, with `CONTEXTSTREAM_QUEUE_WRAPPERS=cargo`, `run --tool check -- 'cargo test -p api'` sends `cargo test -p api`.
2. **README: where to set the variable, and what counts as a wrapper.** `README.md:195`.
   - The section's header says to set variables in "the local MCP process, editor hooks *or* shell that runs the check". This one must be seen by **both** the editor's hooks and the shell that runs the hook's command (see hunt 3).
   - The text never says that the wrapper must take no options or arguments of its own and must stand first.
   - Proposed text for the "What it controls" cell:
     > Comma-separated names of local queue wrappers: programs that take no options or arguments of their own, wait for a free slot on a shared machine, then run the rest of the line as the command (`queue-slot cargo test`). A check that starts with a listed wrapper that is a program on `PATH` is routed as the check alone and sent without the wrapper. When it runs locally, it runs as typed and waits for its slot. Set it where both your editor's hooks and the shell that runs the command see it (for Claude Code, the environment Claude Code starts in). Names use ASCII letters, digits, `.`, `_` and `-`; other entries are ignored. The MCP `check` tool sends its command as given.
3. **The hook and `run` read the variable separately and can disagree.** This is pinned by my test, `3d61f7d3`.
   - **Hook names the wrapper, `run`'s shell does not.** The line is handed over, and `run` sends it as typed with the wrapper (`queue-slot sh -c …`). Declined, it runs here once, as typed, in its queue.
   - **If the real API ran a wrapped line** instead of declining it, the check would end 127 there ("not found"), a failed check but not a wrong pass. I could not check how the API treats it.
   - **Options:** have the hook pass the wrappers it read past to `run` (`run --queue-wrapper <name>`, still checked against `run`'s `PATH`), or rely on the README text of (2). I lean to (2) alone: in Claude Code the hook and the Bash tool inherit one environment.

## Nits
- **Test comments call `pool-heavy` "a real wrapper's name".** See `crates/mcp-client/src/check_routing.rs:1092` and `crates/mcp-server/tests/hosted_run.rs:665`. That tells public readers it is a real tool. Suggest: "a name some machines give their wrapper".
- **The README says "letters, digits".** The code takes ASCII only: `pöol-heavy` and `pool-heavy` with a zero-width space are both ignored whole. Covered by the text in should-fix 2.
- **An ignored entry is ignored silently**, for example `/usr/local/bin/pool-heavy`. Consider one stderr line from `run --verbose` naming the ignored entries.
- **Names are case-sensitive.** `Pool-Heavy` listed does not match `pool-heavy` typed. That is consistent with `PATH` lookup on Linux; worth saying only if a macOS user asks.
- **Pre-existing from c61f220d, now applying to every named entry:**
  - `hosted_run::step_programs` reads past a named wrapper wherever it stands (after `env`/`timeout`). This only changes 75 versus 127 on a decline, with `--tool` typed by hand.
  - `installed_in` takes any file, executable or not.

## Hunt points
1. **Unset means main, byte for byte: holds.**
   - **Method:** one harness (`review-scratch/queue_wrapper_parity.rs`) ran on main 83f17050, on c61f220d and on a79b5802.
     - It runs 21 lines with forced routing on and off. Each line goes through the real PreToolUse hook (its answer), then `run` (routed), then `run --tool check`, against a service that records what it is sent and declines, so the line also runs here.
     - Recording `pool-heavy`, `queue-slot`, `nice` and `cargo` programs on `PATH` note what ran here.
     - The lines: with and without `pool-heavy`/`queue-slot`, the wrapper by path, quoted values, `FOO=1`, `cd sub && … | tail`, `timeout 60` before and after, `git status && …`, `'cargo'`, `CONTEXTSTREAM_HOSTED_TOOLS=off`, a newline, `cargo fmt`, `nice`, and a wrapper not installed.
   - **Result:** the report covers the hook's answer, what was sent, exit, stdout, stderr and what ran here. For the variable unset, `""`, `" , ,"` and only invalid entries (`/usr/local/bin/pool-heavy,pool heavy,*,'pool-heavy',pool-heavy/`), it is identical to main's on all 168 report lines.
   - **The comparison is sensitive:** c61f220d differs from main on 44 of them.
   - **By reading the code:** with an empty list, `queue_wrapper` is `None`, so `behind_queue_wrapper` is the line, `installed` is main's, `fill` is main's, the hook's `matched` is the line, `sent` is the line, and `step_programs` has no extra arm. `words` is main's.
2. **Set means c61f220d's behaviour for the named program and nothing wider: holds.**
   - With `pool-heavy`, and with ` other-slot ,,pool-heavy,pool-heavy, /x/y `, the same report is identical to c61f220d's on all 168 lines.
   - Both rules (plain words up to the wrapper; a program found on `PATH`) apply to every entry, and an entry cannot hold a character that is not plain.
   - A gap between commas, a duplicate, uppercase, unicode, `.`, `..`, `-`, `--`: all as expected. `.` and `-` are accepted as names but are never a file, so they are never read past.
   - A list of 20,001 entries: the hints fetch, the hook and both runs took 0.16 s together.
   - Naming a program that is not a wrapper is accepted: should-fix 1, with the table.
3. **Where the variable is read.**
   - It is read once per process: `command_rewrite::routed_bash` and `hosted_run::run_with_verbosity` each call `queue_wrappers_in_env()` once, and the list is passed down as a value.
   - It is **re-read, not passed** on the rewritten line, which stays `'<bin>' run --tool '<tool>' -- '<line>'`.
   - **Disagreement, hook named and shell not:** sent with the wrapper, then runs here once as typed (should-fix 3, test `3d61f7d3`).
   - **Disagreement, shell named and hook not:** the hook never hands the line over and it runs as typed (= main). Never run twice, and the queue is never skipped here.
   - **A line can set `run`'s list.** For example, `export CONTEXTSTREAM_QUEUE_WRAPPERS=cargo; cargo test -p api`: the hook hands over the `cargo test` item after `;`, and `run` then sends `test -p api`.
     - Each half is tested separately; the combination is reasoned.
     - It is the same class as `export CONTEXTSTREAM_HOSTED_TOOLS=…` on main, and only an agent's own line can do it.
4. **No internal name in the public client: holds.**
   - `git grep pool-heavy` finds it only in the two red tests (on purpose; see the nit on their wording).
   - The code, help text, README and `docs/data-handling.md` use `queue-slot`.
   - No other internal host, path, tool or crate name is in the diff from 83f17050.
   - `public_boundary.py` passes.
   - The README and docs text is true. The README is not enough on its own (should-fix 2).
   - The commit messages of a4438ab5 and bd7c0ce7 name `pool-heavy` and "the review". Leave that out if the branch is squashed.
5. **The MCP `check` tool:** a line passed to it with the wrapper is sent with the wrapper, as on main and c61f220d. This is an inconsistency rather than a fault: it gives a decline (or a 127 there), never a wrong pass, and our agents call `check` with bare commands.
6. **Gate: all green on `3d61f7d3`** (table below).

## Commands run
Every cargo command was typed plainly or with `remote` (where its output went to a file), one per call. Each ended `[ran remotely: N s]`; none compiled here.

| Command | On | Where | Result |
|---|---|---|---|
| `cargo test -p mcp-server --test queue_wrapper_parity -- --nocapture --test-threads 4` (scratch file) | main 83f17050 | MachineStream (97.6 s; rerun 4.0 s after normalising paths) | 4 reports: unset, empty, commas, invalid |
| same | a79b5802 | MachineStream (18.5 s) | the 4 reports identical to main's |
| `remote cargo test -p mcp-server --test queue_wrapper_parity parity_ -- --nocapture --test-threads 6` | a79b5802 | MachineStream (4.1 s) | 6 reports: unset, empty, commas and invalid = main; named and named-among = c61f220d |
| same | c61f220d | MachineStream (17.2 s) | the reference for "named" |
| `remote cargo test -p mcp-server --test queue_wrapper_parity set_named_entries -- --nocapture` | a79b5802 | MachineStream (3.0 s) | the table in should-fix 1 |
| `cargo test -p mcp-server --test hosted_run with_no_queue_wrapper_named` | a4438ab5 | MachineStream (11.5 s) | **red** as claimed (exit 23, sent without the wrapper) |
| `cargo test -p mcp-client --lib with_no_queue_wrapper_named` | a4438ab5 | MachineStream (24.5 s) | **red** as claimed (`program` = `cargo`) |
| `cargo test -p mcp-server --test hosted_run` | `3d61f7d3` | MachineStream (15.6 s) | 15 passed, including the new test |
| `cargo fmt --all -- --check` | `3d61f7d3` | MachineStream (3.9 s) | clean |
| `cargo clippy --workspace --all-targets -- -D warnings` | `3d61f7d3` | MachineStream (80.7 s) | clean |
| `remote cargo test --workspace --all-targets --no-fail-fast` | `3d61f7d3` | MachineStream (414.0 s) | 89 test binaries: 6438 passed, 0 failed, 26 ignored |
| `python3 -I .github/scripts/public_boundary.py` | a79b5802 | here | "Public boundary verified for v1.0.164." |
| `python3 -m unittest test_public_boundary` (in `.github/scripts`) | a79b5802 | here | 9 passed |
| `git fetch origin` | at the end | here | `origin/main` still 83f17050; `origin/fix/run-queue-wrappers-opt-in` still a79b5802, so no rebase was needed |

Not run: the real-stack suites (nothing they test changed) and `npm test` (no JS changed).

## Not verified
- **What the real API does when called with a line that still carries a wrapper.** That is should-fix 3, and the MCP `check` tool direct. Does it decline, as in my stub, or run it there and end 127?
- **A real `sudo`, a real `bash` reading a binary, and `/usr/bin/time`.** The harness used a recording `sudo` and a shell-script `cargo`, and the remote runner has no `/usr/bin/time`. Their effects are reasoned from documented behaviour.
- **Claude Code's Bash tool environment versus its hooks' environment, end to end.** Disagreement was simulated by giving the two processes different environments.

## CHANGELOG (release after 1.0.164)
- **A check behind a local queue wrapper is routed as the check it runs, for the wrappers you name in `CONTEXTSTREAM_QUEUE_WRAPPERS`.** On a shared machine where heavy jobs wait for a slot (`queue-slot cargo test …`), list the wrapper (comma-separated program names; none by default). Where it is a program on `PATH`, the check goes to the hosted runner as `cargo test …`. Wherever it runs here, it runs as typed and waits for its slot. With the variable unset, every command is handled exactly as in 1.0.164. Set it where both your editor's hooks and your shell see it.

## Operator runbook (needs the agents' machine configuration; not done here)
On 1.0.164 nothing reads past `pool-heavy`. On the next release only the list does, so our agents need the variable. Older clients ignore it, so set it **first**, then roll the client:
1. Where the orchestrator sets `CONTEXTSTREAM_HOSTED_TOOLS=always` for agent sessions, add `CONTEXTSTREAM_QUEUE_WRAPPERS=pool-heavy` in the same place.
   - It is not in `~/.agent/agent-run`. It is in that script's parent environment.
   - The editor, its hooks and its Bash shells inherit it from there.
2. Check it in a new agent session: `tr '\0' '\n' < /proc/<claude pid>/environ | grep CONTEXTSTREAM_QUEUE_WRAPPERS`. Expected: `CONTEXTSTREAM_QUEUE_WRAPPERS=pool-heavy`.
3. After the client update: in an agent session, a Bash call of `pool-heavy cargo check -p <crate>` is shown rewritten to `'<…>/contextstream-mcp' run --tool 'check' -- 'pool-heavy cargo check -p <crate>'`, and its output ends `[ran remotely: N s]`.
4. Undo: remove the variable. Lines behind `pool-heavy` then run here as typed (1.0.164 behaviour) and wait for a local slot.
   - What that costs: heavier load on the shared machines.
   - Nothing fails.
