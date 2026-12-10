# Result: prompt hook deadline, round 2 (NOT to be landed: status notes only, drop this file before merging)

**Status: IN PROGRESS** (draft kept current while the work runs; the final verdict replaces this line).

Branch `fix/prompt-hook-deadline-2`. Main (140f2820, which holds release 1.0.163) is merged in.

## Done so far

- B: fixed. Red 615478c2, green 6ed5145e, plus 7584368d for the named clients.
  - Nothing is recorded as shown until it is printed, and at the deadline the hook prints what it had.
- Stop 12 s: red 98c62284, green 7fd94a27.
- Merge 72062cf3: `origin/release/1.0.163-work`. Only `user_prompt_submit.rs` conflicted (the release's `&cwd` argument to `fetch_hook_context`).

## In progress

- The transcript capture's lock waits block the hook's one runtime thread and starve the context fetch beside it. Red test next, then the fix.

## Checks so far (head 72062cf3, all remote)

- fmt --check: clean. clippy -D warnings: clean.
- Full test suite: one failure, `run_progress_hooks::review_a_keep_alive_that_dies_after_claiming_a_prompt_does_not_lose_it`. It fails the same way on main 140f2820.
- Timing tests, 10 runs in a row: all passed. The runs went to this shared machine by mistake (a `bash -c` loop is not taken remotely). The remote repeat is in progress, 1 of 10 passed so far.
