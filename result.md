# Third cold look: the tool-call hook (PreToolUse) answers by its own deadline (NOT to be landed: review notes only)

**Verdict: NOT READY.** Code head of this branch: `0fbc4651` (on `d8d6e043`, on main `83f17050`, which has not moved).
- M1 (the deadline dropped the remote-check routing's rewrite) is a must-fix. It is fixed here: red `ce131fc2`, green `7960490c`.
- M2 is a must-fix by this round's own rule, and is left to the author. The tool hook's own policy blocks are decided after the deadline has started, so the deadline answers allow where the released hook printed a block. Test committed `#[ignore]` (`0fbc4651`).
- Everything else holds. A–E were re-checked against main: (a) to (e) hold, and the byte comparison is identical apart from Cursor's intended difference. Every red commit fails for its stated reason. The gate is green.

## Must-fix

**M1 (fixed here). The tool hook's deadline dropped the routing's rewrite, so the line ran as typed on this machine.**
- `pre_tool_use.rs` (at `d8d6e043`, lines 2625–2627) started the deadline before `command_rewrite::routed_bash` (2653–2666).
- `routed_bash` reads the disk: the config, the hints cache, and `check_routing::route` (the store `check-times.json`, PATH, cache folders).
- So a read past the deadline made the hook answer `{}`, and Claude Code ran `cargo test …` locally. The released hook waited, then printed the rewrite.
- Fix: a Claude Code (non-Codex) `Bash` call, unless routing is off in the environment, gets its deadline once the routing has decided (`may_be_routed`, `waits_for_routing`). This is how a gate call gets its deadline once the gate has let it through.
- Cost: those calls are not covered by the deadline during `run_progress::tool_started` (its lock wait has no limit) and the routing reads. That is as released, and as the gate calls already are.
- Test: `tests/tool_hook_rewrite_deadline.rs::a_rewrite_the_routing_decides_near_or_past_the_deadline_is_the_answer`. The check timings come from a FIFO that answers at 0.6 s or 1.5 s, with a 0.8 s budget.
  - At `ce131fc2` it is red: "the hook answered {} after 805ms".
  - At `7960490c` it is green.
  - On released main it passes.
- Guard test `a_line_no_tool_takes_still_answers_by_the_deadline`: a line no tool takes still gets the deadline. It is green on the branch, and fails on main, which has no deadline.

**M2 (left to the author). A policy block decided past the deadline is answered with the deadline's allow.**
- The non-gate deadline starts at `pre_tool_use.rs:2642/2662/2680/2816`, before every block the hook decides itself:
  - the init gate (2822–2868, Hard);
  - the misrouted plan event (3088) and the plan-quality block (3111), both Hard;
  - the handoff-file guard (3290) and the auto-memory guard (3337), both Hard;
  - the index warm-up stop (3513).
- The steps before them wait on the disk, on locks and on the API: prompt/session-init state, the mid-run notice lock, ContextAgents, `drain_now_sync` (≤1.5 s) and config.
- A block decided between the budget (3 s) and the client's 5 s used to be the answer. Now `{}` (Claude Code) or `{"permission":"allow"}` (Cursor) is, and the call runs.
- Past 5 s the released hook was killed and the call ran too, so the difference is the 3–5 s window. That window is the "slow but not dead" regime the deadline exists for.
- Test: `review3_an_init_gate_block_decided_past_the_deadline_is_the_answer`, `#[ignore]`. The session-init state answers at 1.5 s with a 0.8 s budget.
  - Branch: red, "answered {} after 795ms".
  - Released main: passes, with a deny.
- The fix is a decision for the author or owner. Either:
  - (a) defer the deadline for calls such a block can stop until that decision is made. That covers MCP calls while init may be required, CS calls `misrouted_plan_event_message`/`capture_plan_quality_block_message` flag (both pure, so they can be computed up front), writes to a conventional handoff path or to Claude auto memory, and discovery tools during a possible warm-up. This shrinks the deadline's reach a lot; or
  - (b) the owner accepts in writing that these workflow blocks fail open at the deadline, as at a client timeout, and the CHANGELOG says so.
- The author's result calls them "local soft blocks". Five of the six are `RuleClass::Hard`.

## Should-fix

- **S1. The deadline's take can be lost when the hook's own thread ends the process first.**
  - In `answer::give` (`answer.rs:107–113`), a hook thread that finds `ANSWERED` taken by the deadline returns `false`. `main` then flushes, does `shutdown_timeout`, and returns, which exits the process.
  - The deadline thread may be between its swap (`answer.rs:162`) and its write, or in `record_until`.
  - Result: an exit with nothing printed, or the deadline's records cut. The author lists the second as "rare, minor".
  - It is the one way the `publish`-before-`give` guard (`pre_tool_use.rs:2412`, a block published as the deadline comes) can still print nothing.
  - Fix: in `give`, when the deadline took the answer, never return; park until the deadline thread's `end_now` (bounded by `end_by`).
  - No deterministic test is possible (a µs race). Removing the `publish` line turns no test red (see guards).
- **S2. On macOS and Windows the clock still starts at `main`.** Most Claude Code users are on macOS.
  - The process starts at `main` + 0, so it ends at `main` + 3.5 s by default (4.75 s at the maximum budget).
  - A first run of a just-updated binary (Gatekeeper/XProtect, Defender) or a cold page-in before `main` of more than about 1.5 s puts the end past Claude Code's 5 s. The answer is past 5 s once that pre-`main` time is over 2 s.
  - Fix: read the start on macOS (`sysctl` `KERN_PROC_PID` → `kp_proc.p_starttime`) and on Windows (`GetProcessTimes` creation time) against the wall clock, with the same 60 s cap.
  - Until then, the deadline does not hold for those users when the binary starts slowly. Not compiled or run here: no target.
- **S3. The timing tests' lower bounds are not load-proof any more.**
  - Since `98e31e50` the deadline counts from the fork (`/proc` start time, rounded down to 10 ms). The tests start their clock after `spawn()` returns.
  - On a loaded box, fork-to-return eats the slack:
    - `a_tool_hook_without_its_variable_keeps_a_deadline_of_three_seconds`: `>= 2950`, measured 2997–3000, so about 47 ms;
    - `the_deadlines_allow_of_the_context_call_clears_the_requirement`: `>= 700` at 800, already loosened once in `c1eec288` after a 795 ms run;
    - the two `>= 1400` at 1.5 s.
  - The author's "a loaded machine only moves those times further from the floor" is no longer true.
  - Fix: take `started` before `spawn()` in the runners (`tool_hook`, `answered`, and the prompt/stop equivalents). The floors then cannot fail early, and the upper bounds keep more than 500 ms.

## Nits
- Guards with no test: the `publish` before `give` (`pre_tool_use.rs:2412`), and the deadline's `mark_state_changed` record (`2606`). Removing either leaves every suite green.
- Compliance events are still emitted before the print: the init gate's "blocked" Fail, the tip's `tip_shown`, and `record_local_practice_if_proven`. A deadline that answered allow leaves telemetry saying "blocked" or "tip shown".
- The grounding state's read-modify-write has no lock. Parallel tool calls lose a count. This predates the branch.
- On Windows a `rename` over a file another program has open without delete-sharing (antivirus, indexer) fails, and the count is lost: no write in place now. Rust's own readers share delete.
- For clients without a deadline (Codex, Cline, Windsurf) the prompt hook's process can now live up to 1.5 s after its answer while the transcript queue's lock is held (`wait_before_ending`, S1 of review 2). The pipes are released first, so this matters only to a client that waits for the exit.
- Prompt-marker copies `.prompt.tmp.<pid>.<seq>` (about 200 B each) are left only by a process cut between write and rename. At worst one per prompt on a disk stalled at that instant, so well under 1 MB a week. They are pruned weekly. Acceptable.

## Hunt answers
1. **Blocks.**
   - The gate (push/PR/complete) and the team-memory guard: no deadline runs until they decide. The block is printed before, at and after the budget. A gate that cannot decide allows at its own 2.5 s, as released. With M1, a Claude Code `git push` is deferred twice over.
   - The rewrite: M1, fixed. Policy blocks: M2.
   - What clients do with the answer:
     - Claude Code: `{}` exit 0 is an allow; a timeout is a non-blocking error and the call runs.
     - Cursor: the allow is explicit. Its behaviour on a timeout was not observable.
     - Windsurf, Cline and Codex have no deadline.
   - Reverse (an allow made a block for ever): the deadline only prints an allow, or a block the hook published, and writes no blocking state. A stop whose window record was cut repeats only while each hook is cut after its print. No stuck session found.
2. **Lent.**
   - Where the loan lives: `MidRunSessionState.lent` (notice, pid, ms). It is taken back by any claimer (`take_back_unprinted`) once the pid is dead or after 30 s. The print's record removes it, with a 500 ms lock wait.
   - Closed pipe: the print fails, no record, and the notice comes back after the pid exits.
   - Kill after the print: the record is not made, so the notice is shown once more.
   - Parallel calls: the second hook skips a notice lent to a live pid.
   - Pid reuse: delays it by up to 30 s.
   - Windows: always "running", so 30 s.
   - Older binary: serde drops `lent` on any rewrite of the session file by an old hook or by an old detached background poll. The MCP server keeps its fallback in memory and does not write the file. So the window is the old processes in flight at the update, seconds. A notice is lost only if it was lent at that instant and its hook also failed to print. Acceptable.
   - Shown twice: once per failed record (lock held past 500 ms, a kill, or `end_by`). Unbounded only while that cause persists.
   - Server: requests are byte-identical (see 5); `consume_notices` is unchanged.
3. **Record after print, one print.**
   - Tool-hook records made after the print:
     - the notice loan;
     - the ContextAgents ledger;
     - `clear_context_required` (both paths);
     - `claim_session_context_tip`;
     - the surface-nudge once-per-session claim;
     - the index-wait window;
     - the shell-nudge cooldown;
     - the edit-card claim;
     - the grounding count;
     - the deadline's `mark_state_changed`.
   - Writes still made before the print:
     - `mark_state_changed` in `emit_telling` (as released);
     - compliance and practice (nit);
     - `observe_tool_args`, `tool_started`, `check_timing::stamp`, `cleanup_stale`, `clear_index_wait_window`, `cleanup_stale_subagents`. None of these says "shown".
   - Every `return` in `handle` follows `give`/`emit`/`emit_telling`, and the rewrite uses `answer::give`. There are no other prints or exits in the hook or its callees (grep). The only `process::exit` is Windsurf's exit 2 after the print. Panics are as released.
   - One exit without a print remains: S1.
4. **Clock and process.**
   - Linux: the `/proc` start is the fork, in ticks (10 ms) against `CLOCK_BOOTTIME`, capped at 60 s.
   - Elsewhere: `main` (S2).
   - End: `_exit(0)` at `min(deadline+0.5 s, start+4.75 s)`. stdout/stderr are dup2'ed to `/dev/null` first, so a thread stuck in D state cannot keep the client's pipes. Detached children get null stdio.
   - Range: `parse::<u64>` then a clamp to 500..4500. Anything not a number gives 3000; `0` gives 500 (unit test).
5. **Byte comparison.** I built my own harness: `tmp/zz_review3_compare.rs`, not committed.
   - Inputs: 33 client × scenario cases, each with every API request, stdout, stderr, the exit code and every file under HOME.
     - Clients: Claude Code, Codex, Cursor, Cline, Windsurf, Gemini CLI. Gemini CLI has no tool hook, so its session start and two prompts were run.
     - Scenarios: plain allow and first call, session start then MCP call (init gate), gate-blocked push, rewritten line, notice pending, plan block, indexed grep and edit, unindexed shell search, context tip, warm-up stop.
   - It ran on main `83f17050` and on this branch `7960490c` (`0fbc4651` adds only an ignored test). Output was normalised with `tmp/cmpnorm.py`.
   - Main against main (the first 30-case version, run twice): identical. The final 33-case version ran once on each side.
   - Main against the branch: 32/33 identical, Windsurf's exit 2 included. Cursor's indexed edit differs only in the intended `e278d6aa`: no `/graph/impact-analysis` request, no edit-card cache, no `edit_safety:` claim.
6. **Cursor.**
   - Cursor's allow is `{"permission":"allow"}` and carries no text. Only `deny.agent_message`, or `postToolUse` with its own disjoint once-tokens, can carry any.
   - Released Cursor used up, unseen:
     - the edit-card claim (by session);
     - the skill-share claim;
     - the grounding count and the shell-nudge cooldown, which are kept by folder and so cost the Claude Code sessions in the same folder.
   - Cursor never showed any of these, so nothing is newly unseen. Blocks still carry text to Cursor.
7. **Job 2.**
   - S1: margin `min(500 ms, budget/4)`, and the end waits for the queueing. At the cause.
   - S2: the ContextAgents hint is gated on `answer_carries_text`. At the cause.
   - S3: `let_go_of_output()` in `give`. At the cause; a no-op on Windows.
   - The nits are fixed as described.
   - Every red commit fails at itself for its stated reason (table below).
   - Grounding state: uuid copy plus `rename`. That is atomic on POSIX; Windows is a nit above. The sweep removes only `<name>.*.tmp` copies with an mtime older than 1 h, so it cannot take one being written.
8. **Tests.**
   - Ten runs in a row of `prompt_hook_deadline`, `tool_hook_deadline`, `stop_hook_deadline`, `hooks_keep_their_budget` and the new `tool_hook_rewrite_deadline`: 10/10. Each run: 26, 21, 3, 3 and 2 passed respectively (1 ignored, M2), about 25 s per run.
   - The upper bounds keep 500 ms or more, by the author's table and the run times. The lower bounds can flake (S3).
   - Guards removed one at a time; each turned its test red:
     - the gate deferral: the gate block test, Cursor row (Claude Code is now also covered by M1);
     - the team-guard deferral;
     - `take_back_unprinted`;
     - the notice loan's record ("shown twice");
     - the deadline clearing the context requirement;
     - `let_go_of_output` in `give`.
   - Two guards have no test (see the nits).
9. **Gate:** green, see below.

### Red commits (each run at the red commit; the test text at `d8d6e043` is unchanged except where noted)
| red | fails with | text later |
|---|---|---|
| 2e27e3d1 | Claude Code hook "had not ended after 8 s" (both tests) | formatting only |
| e0d281b0 | "the notice the first hook never printed is gone" | same |
| 3752ba07 | tip "still owed" fails; "cleared by an answer never printed" | tip test gained asserts (stronger) |
| 619a9384 | "reminder … used up", "card … used up" | same |
| be22966e | "nudge … held back", "stop … is spent" | same |
| ed8d3893 | "reminder … was counted" | same |
| 2cca2bf6 | "an answer never printed recorded […dependency-upgrader] as suggested" | same |
| 099efe75 | "Cursor's call, which showed nothing, used up the reminder" | same |
| 32b61e88 | "the grounding state is cut (EOF …)" | same |
| e193a84f | "an old leftover copy stayed" | same |
| ee0b76a7 | `{}` after 19 ms at 500 ms; 2/5 prompts missed the queue | same |
| deb0fc37 | Windsurf prompt "printed nothing and the ledger holds … as suggested" | same |
| bc9768e1 | "stdout closed after 2.035s … waited for the records" | same |
| c473cd71 | "a send the deadline cut counted as a failure" (2 of 2 runs) | formatting only |
| 94b08c4c | Windsurf "notice counts as delivered" | same |
| b84aef2d | "kept the credit holds file's lock while it waited" | same |
| 8cb2d3e2 | "API answered 502 and the reply was cleared" | same |
| 6a74e873 | "the turn went again paired with another message" | same |
| 3fbbc0ff | "the context gate's state is cut (EOF …)" | same |
| 11005f69 | "old leftover copies stayed" | same |
| 3ef9df51 | prompt 3.008 s, Stop 3.506 s, tool 3.506 s "past its 2 s deadline" | same |
| 63b66063 | "the session-start text went with an answer that was never printed" | same |

## Commands run (all `[ran remotely: N s]` unless said)
- `cargo test -p mcp-server --test tool_hook_rewrite_deadline`:
  - at `ce131fc2`: 1 failed (red), 2.0 s;
  - at `7960490c` with `--test tool_hook_deadline`: 23 passed, 32.6 s;
  - with `--include-ignored`: the M2 test fails, 27.6 s.
- The same file on main `83f17050` (copied in, uncommitted):
  - rewrite test passed, deadline guard failed (no deadline there), 34.3 s;
  - M2 test passed, 26.3 s.
- Byte harness: `cargo test -p mcp-server --test zz_review3_compare -- --nocapture`. Branch: 76.0 s and 107.7 s. Main: 99.6 s, 75.5 s and 107.8 s.
- Red commits: from a worktree of the red commit, `cd <tmp worktree> && remote cargo test -p mcp-server --test <file> <filter>`, one call each, 22 commits, 5.5–24.7 s each.
- Guard removals: the same form at `0fbc4651`, 8 calls.
- Timing ×10: `cargo test -p mcp-server --test prompt_hook_deadline --test tool_hook_deadline --test stop_hook_deadline --test hooks_keep_their_budget --test tool_hook_rewrite_deadline -- --skip nothing_<i>`, i = 1..10. All passed; 50.7 s for the first run, then 25.3–25.4 s.
- `cargo fmt --all -- --check` at `0fbc4651`: clean (4.3 s).
- `cargo clippy --workspace --all-targets -- -D warnings`: clean (99.4 s).
- `cargo test --workspace --all-targets --no-fail-fast` at `0fbc4651`:
  - 91 binaries: 6464 passed, 0 failed, 25 ignored. The 24 ignored before this branch, plus M2's.
  - 429.6 s.
- Nothing compiled on this machine. No real-stack suite applies (none in this repository).

## Could not verify
- Real Claude Code, Cursor, Windsurf and Gemini CLI handling: what Cursor does on a timeout or empty output, and whether a client waits for the exit or for the pipes.
- macOS and Windows: the process start (S2), `end_now` with `process::exit`, rename semantics.
- Uninterruptible disk waits (need root). Server de-duplication of resent coaching turns or transcripts.

## When M2 is settled
Land the code head without this file. The author's CHANGELOG lines stand, plus:
- "Claude Code: a shell line the remote-check routing hands to `contextstream-mcp run` is never answered by the tool hook's deadline; the hook waits for the routing's decision, as before."
- And, if M2 is accepted rather than fixed: "A workflow block the tool hook decides after its time limit (init first, plan checks, handoff/memory files, the index warm-up stop) lets the call through, as a timed-out hook does."
