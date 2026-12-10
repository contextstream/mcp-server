# Fourth cold look: the tool hook's deadline after fix/hook-deadline-4 (STATUS, in progress)

Branch `review/hook-deadline-4`, from the code head `9e9c187c` (not the result.md commit 46ca6ebd).

## Done so far
- Gate on 9e9c187c: `cargo fmt --all -- --check` clean (MachineStream 4.8 s); `cargo clippy --workspace --all-targets -- -D warnings` clean (85.7 s);
  `cargo test --workspace --all-targets --no-fail-fast` 6485 passed, 0 failed, 24 ignored (all opt-in, none of this branch) (440.4 s).
- S1 guards, each removed alone, `cargo test -p mcp-server --lib hook_handlers::answer` (MachineStream):
  - give's wait removed: 1 red (give after the deadline: exit 3);
  - hook_done's wait removed: 1 red (exit 4);
  - hook_done's take removed: 1 red (the deadline printed after hook_done);
  - the deadline's `DEADLINE_ENDS_BY.set` removed: 2 red;
  - `main`'s `hook_done()` call removed: the six deadline suites stay green (69/69, 45.0 s): no test covers the call.
- M2(a): no in-process path found that turns a decided block into an allow; the remaining loss is the client's own 5 s
  for a decision that has not been made (b).
- M2(b): coverage mapped (see final report); pre-deadline writes newly moved ahead of the deadline: the hourly init-entry
  touch (Claude Code MCP calls), the prompt-state sweep (Cursor MCP calls; discovery tools in an unindexed checkout).

## Next
- telemetry probe; merge with 21a9ba39; deadline suites x5; red (ignored) tests for the uncovered prefixes.
