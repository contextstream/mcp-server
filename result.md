# Cold review: `fix/run-looks-past-pool-heavy` (e9c60efb on 83f17050 = 1.0.164)

**Verdict: READY TO LAND at `c61f220d`** (`review/run-looks-past-pool-heavy`; the `result.md` commit above it is not to be landed): e9c60efb plus the two must-fixes below, fixed red then green. **e9c60efb by itself is NOT READY.**
The should-fixes below do not block landing. They are for the owner to decide.

Commits on top of e9c60efb:
- `f3a5d71d` test(run) (red): what was wrong, as tests.
- `278e7dc7` fix(run) (green): the wrapper is read past only as a plain word that is a program on PATH.
- `ee8647a9` test(run): the tests named one of our private crates; they now say `-p api`.
- `c61f220d` test(hooks): only a check behind the wrapper is handed over; a second line stays outside `run`.

## Must-fix (both fixed here)

1. **Lines with no wrapper were changed before being sent.** `queue_wrapper` split the line on blanks, ignoring quotes. So a `pool-heavy` inside another word was cut out of what `run` sent to the service:
   - `FOO="a pool-heavy b" cargo test -p api` was sent as `FOO="a b" cargo test -p api`.
   - The API's own hint pattern takes quoted values, so the hook handed this line over.
   - Same for a quote opened before it (`A="'" B=' pool-heavy x' …`), an escaped blank (`FOO=a\ pool-heavy …`), `$( … )`, backticks, and `x\pool-heavy` (whose shell word is `xpool-heavy`).
   - This changed the command sent for a line that, at shell level, has no wrapper. Main sends it as typed.
   - Fix: `crates/mcp-client/src/check_routing.rs` `queue_wrapper`. The wrapper and every word before it must be plain: none of `' " \ \` $ ( )`. Any other line is read as typed. A miss only means the line runs here as typed.
   - Tests: `check_routing::tests::a_wrapper_word_the_shell_reads_inside_another_word_is_no_wrapper`; `tests/hosted_run.rs::a_wrapper_word_inside_a_quoted_value_is_sent_as_typed` (red before: the service was sent `FOO="a b" sh -c …`).
2. **A customer's command that used to run now ends with exit 75, or runs remotely without their wrapper.** This happens where `pool-heavy` is not a program on PATH (their own shell function or alias, which Claude Code's Bash tool runs, or nothing):
   - The hook matched the bare check.
   - Routing said "wrapper not installed" and so `Hosted(NotInstalledHere)`. This applies with the hook's PATH and before any timing. Forced mode reaches the same result.
   - The line was handed to `run`. Its `bash -c` cannot see a function or alias.
   - If the service took the line, the check ran remotely without the person's wrapper.
   - If the service declined it, nothing ran, with exit 75 "pool-heavy is not installed on this machine".
   - On 1.0.164 the line was never rewritten, so the person's shell ran it.
   - `run -- 'pool-heavy …'` typed by hand (editors without the hook) was also sent, then ended with 75. On 1.0.164 it ran as typed.
   - Fix: the wrapper is read past only where it is a program found from the line's folder with that process's PATH. The new `check_routing::queue_wrapper_found` / `without_queue_wrapper_in` do this check:
     - the hook (`command_rewrite.rs`: `rewrite_routed`/`rewrite_wrapped_command` take `wrapper_found`, used through `hinted`)
     - `run` (`hosted_run.rs` `try_remote_inner`: `sent`)
   - Anywhere else the line is exactly what it is on 1.0.164.
   - On our machines the editor's PATH, which its hooks inherit, has `/usr/local/bin`, where `pool-heavy` is. I checked this on this machine through `/proc/<claude pid>/environ`. So the feature still works there; tests confirm it.
   - Tests: `tests/hosted_run.rs::a_line_whose_wrapper_is_not_on_path_is_left_to_the_shell_as_before`. It runs the real PreToolUse hook. Red before: the hook handed the line over with no wrapper on PATH; on the fix it leaves it, and still hands it over when the wrapper is on PATH. Also red before: `run` sent it and ended with 75; on the fix the service is not asked and the shell answers with 127, as on 1.0.164.
   - Also: `command_rewrite::tests::a_line_whose_wrapper_is_not_found_here_is_left_as_typed` and `check_routing::tests::only_a_wrapper_found_on_path_is_read_past`.

## Should-fix (not done; for the owner)

1. **A customer's own `pool-heavy` program on PATH is still read past.** Their check goes to the hosted runner as `cargo test …`, without whatever their program does. `pool-heavy` is a word of our machines, hard-coded for every user (`LOCAL_QUEUE_WRAPPERS`).
   - Proposed: make it opt-in. `CONTEXTSTREAM_QUEUE_WRAPPERS=pool-heavy` (comma-separated names; default: none) would be read where `LOCAL_QUEUE_WRAPPERS` is used today: `queue_wrapper` and `hosted_run::step_programs`. Tests pass the list through a seam instead of the environment.
   - Our machines would set the variable in the agents' environment, which the editor, its hooks and `run` inherit.
   - This also takes our tool's name out of the public client.
   - It is a product decision, so I did not make it.
2. **The MCP `check` tool called directly sends `pool-heavy cargo test …` as given.** See `mcp-tools/src/domains/hosted_tools.rs` `run_with_trace`, where `arguments` is unchanged. It behaves the same on main, so it is main's gap, not this branch's.
   - Either strip a found wrapper there the same way (`without_queue_wrapper_in`), or have the tool's description say to pass the bare check.
3. **The author's red commit 6ca5aa7b names one of our private crates in its message.** If this lands by squash, leave that out of the message. History already on origin cannot be rewritten here.

## Nits
- Choice (1) is not byte for byte on one path. `hosted_run::step_programs` reads past `pool-heavy` wherever it stands, also after `timeout`/`env`. So for `timeout 560 pool-heavy cargo test`, a decline with no cargo on PATH now ends with 75 where 1.0.164 ran the line, which would end with 127. This is reachable only with `--tool` named by hand, because the hints never match that line. Hook, routing and what is sent are unchanged for it.
- `check_routing::words` reads `pool-heavy\ncargo test` as `cargo test` for routing (program and family). This is part of the unfixed `check_of` newline point. It is harmless: the hints never match a line with a newline, and the hook's tokenizer splits lines (test `only_a_check_behind_the_wrapper_is_handed_over`).
- `program("pool-heavy")` is now `None` (was `Some("pool-heavy")`): harmless.
- In a compound line, a relative wrapper path after its own `cd` list item (`cd x && ./pool-heavy …`) is looked up from the hook's folder. Result: a miss (left as typed).

## Hunt points
1. **What is sent:**
   - For every accepted shape (`[cd X &&] [NAME=value …] pool-heavy [timeout N] CHECK [2>&1 | …]`), the service gets the bare line byte for byte: the line minus the wrapper word and its blanks. Assignments, `cd`, redirects and pipes are those the bare line sends on 1.0.164; nothing new is added.
   - A line after `&&`, `;` or a newline is not sent: anchored hints; the hook wraps only the candidate.
   - A here-document or input redirect is left as typed.
   - The one exception was must-fix 1.
2. **What must not match:** see must-fixes 1 and 2 and should-fix 1. Left as typed, by test: `echo "pool-heavy …"`, `pool-heavy rm -rf target`, `pool-heavy bash -c '…'`, `pool-heavy cargo run`, `pool-heavy cargo publish`, the wrapper given twice, an option or assignment after it, the wrapper after `timeout`, `pool-heavier`. With a newline: no second line is dropped or sent (the change only ever removes the wrapper word); see the nits.
3. **Local fallback:** a passing test proves the line runs as typed (the queue is kept), once, for:
   - a decline (author's test)
   - out of credits
   - a stream cut before output (the same branch a hosted timeout with no output takes)
   - the host's own failure after output
   - a refusal after output

   A stream broken after output ends with 1 and runs nothing here, so nothing is run twice. Test: `a_queued_check_that_falls_back_here_waits_for_its_slot_and_runs_once`. A true hosted timeout was not simulated (too slow); it takes the same `Err(failure)` branches.
4. **Choice (3), exit 75 for a customer:**
   - With remote checks off: as before.
   - With remote checks on and the service taking the line: as before, unless their `pool-heavy` is a program on PATH (should-fix 1).
   - With the service declining: as before. Exit 75 for the wrapper now needs `--tool` named while the wrapper is not on that PATH, which is identical to 1.0.164.
   - "Not installed" is no longer decided by the hook's PATH on behalf of the user's shell: a wrapper not found is simply not read past.
   - On Windows, `missing_program` is `None`, so there is never a 75 there.
5. **Choices (1) and (2):**
   - (1): hook, routing and what is sent are unchanged for `timeout N pool-heavy CHECK`; for `run`'s decline path, see the first nit.
   - (2): timings are keyed by the wrapped line as typed. A long wait for a slot makes that line go remote, and through the family rule so do never-timed bare lines of its family in that checkout. It corrects itself: here-timings stop counting after 7 days. The reverse cannot happen, because a wait only adds time. This is acceptable for shared machines and irrelevant elsewhere.
6. **MCP `check` direct:** the line reaches the service with the wrapper; main does the same (should-fix 2).
7. **Other clients and platforms:**
   - The rewrite is Claude Code only (`pre_tool_use.rs` gate), which this branch does not touch. Cursor, Codex, Windsurf, Cline and Gemini answers are unchanged.
   - For a line without the wrapper, after the fix, every path is byte-identical to main. Before the fix, must-fix 1 changed what `run` sent; the hook's answer itself was unchanged.
   - Windows: a backslash in or before the wrapper → not read; `cmd /c pool-heavy …` → not read; `run` runs `cmd /C` as typed.
8. **Merge with `fix/hook-deadline-3` @ d8d6e043:**
   - No conflicts, whether merged onto e9c60efb or onto this head. Scratch branch `scratch/merge-pool-heavy-deadline` @ `fe30e96d` (local only).
   - The rewrite's answer goes through the deadline branch's single `answer::publish`/`give`. This branch adds no hook exit.
   - The exit 75 path is in `run`, a CLI subcommand, not a hook, so the "one print" invariant does not apply to it. It prints its one line and receipt as before.
   - Suites on the merge: see below.
9. **Gate:** see below. `public_boundary.py` passes. The tests' private crate name is removed (`ee8647a9`).

## Commands run
All cargo commands were typed plainly, one per call, and each ended `[ran remotely: N s]`; none compiled on this machine.

| Command | On | Where | Result |
|---|---|---|---|
| `cargo test -p mcp-client --lib check_routing` | e9c60efb + red tests | MachineStream (30.7 s) | **red** as intended: 1 failed (`FOO="a pool-heavy b"` sent as `FOO="a b"`), 11 passed |
| `cargo test -p mcp-server --test hosted_run` | e9c60efb + red tests | MachineStream (3.2 s) | **red** as intended: 2 failed (quoted value sent cut; hook handed over a line whose wrapper is not on PATH), 11 passed, including the new fallback test |
| `cargo test -p mcp-client --lib check_routing` | fix | MachineStream (6.0 s) | 13 passed |
| `cargo test -p mcp-server --test hosted_run` | fix | MachineStream (17.1 s) | 13 passed |
| `cargo test -p mcp-server --lib command_rewrite` | `c61f220d` | MachineStream (17.5 s) | 12 passed |
| `cargo clippy -p mcp-server --all-targets -- -D warnings` | fix | MachineStream (67.2 s) | clean |
| `cargo fmt --all -- --check` | `c61f220d` | MachineStream (3.8 s) | clean |
| `cargo clippy --workspace --all-targets -- -D warnings` | `c61f220d` | MachineStream (30.7 s) | clean |
| `cargo test --workspace --all-targets --no-fail-fast` | `c61f220d` | MachineStream (361.1 s) | 89 test binaries: 6434 passed, 0 failed, 26 ignored |
| `cargo test -p mcp-server --test hosted_run` | merge `fe30e96d` | MachineStream (29.5 s) | 13 passed |
| `cargo test -p mcp-server --test remote_checks` | merge `fe30e96d` | MachineStream (1.4 s) | 5 passed |
| `cargo test -p mcp-server --test tool_hook_deadline` | merge `fe30e96d` | MachineStream (6.7 s) | 21 passed |
| `cargo test --workspace --all-targets --no-fail-fast` | merge `fe30e96d` | MachineStream (435.1 s) | 90 test binaries: 6476 passed, 0 failed, 24 ignored |
| `python3 -I .github/scripts/public_boundary.py` | `c61f220d` | here | "Public boundary verified for v1.0.164." |
| `python3 -m unittest test_public_boundary` (in `.github/scripts`) | `c61f220d` | here | 9 passed |
| `git merge --no-ff d8d6e043` onto e9c60efb, and onto `c61f220d` | | here | no conflicts both times |

`origin/main` was fetched again at the end and is still 83f17050, so no rebase was needed.
Not run: the real-stack suites (nothing they test changed) and `npm test` (no JS changed).

## Not verified
- What the real API's hint patterns accept. I relied on the test copy the author says mirrors them.
- A hosted run that really times out (simulated by a cut stream).
- Claude Code running a shell function or alias for `pool-heavy` end to end. That the Bash tool sources the user's functions and aliases is known behaviour; the hook-level test reproduces the PATH side.
- The real-stack suites: not run, because nothing here touches them.

## CHANGELOG (release after 1.0.164)
- **A check typed behind the `pool-heavy` queue wrapper is routed as the check it runs.** Where `pool-heavy` is a program on `PATH`, `pool-heavy cargo test …` goes to the hosted runner as `cargo test …` (it takes no local slot there), and wherever it runs here it runs as typed, so it still waits for its slot. A `pool-heavy` that is not a program on `PATH` (your own shell function or alias), or one inside a quoted or escaped value, leaves the line exactly as before.
