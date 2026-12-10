# Result: client release 1.0.165 prepared (NOT to be landed: report only)

- **Branch head:** `release/1.0.165-prep` @ `ac1bb1e3000654d667ed3e73e8226689d3235a8e`, on `origin/main` `83f17050` (not moved at the last fetch), linear, 3 commits, no merge commit.
- **Tree equals the tested merge: yes.** The tree before the release-prepare commit is the tree of merging `0b2e8743` and `21a9ba39`; the merge has no conflict.

```
$ git merge-tree --write-tree 0b2e8743 21a9ba39
2b92014c4ebbf01dfebad0fa11d18b6eced103eb          (exit 0: no conflict)
$ git rev-parse 'HEAD~1^{tree}'
2b92014c4ebbf01dfebad0fa11d18b6eced103eb
$ git diff --stat 2b92014c4ebbf01dfebad0fa11d18b6eced103eb HEAD~1
                                                  (empty)
```

- Nothing had to be subtracted: neither branch carries a `result.md`, `STATUS.md`, `FIX-STATUS.md` or a `review/` folder, in its tree or in any commit (`git log --name-only origin/main..<head>` for both: none). `plugins/review/` is in the tree, and is `origin/main`'s own.
- The first commit alone is the tree of `0b2e8743` (`git diff --stat 0b2e8743 HEAD~2`: empty).
- The reviewer's scratch merge `origin/scratch/merge-wrappers-21a9ba39` (`9e9c187c` + `21a9ba39`) differs from this tree only by the two test files of the reviewer's ignored tests (`tool_hook_compliance_events.rs`, `tool_hook_undecided_deadline.rs`), as the brief says.

## Commits

```
ac1bb1e3 chore(release): prepare MCP 1.0.165
c121adfa feat(run): a check behind a local queue wrapper named in CONTEXTSTREAM_QUEUE_WRAPPERS is routed as the check it runs
e1c4c2e7 fix(hooks): the tool-call hook answers and ends by a deadline of its own
```

- `e1c4c2e7`: one commit for the 62 commits of `review/hook-deadline-4` @ `0b2e8743`, the three ignored-test commits included (5 ignored tests in 2 files).
- `c121adfa`: one commit for the 17 commits of `review/run-queue-wrappers-refused-names` @ `21a9ba39`. The private crate's name (in the message of `6ca5aa7b`) and the internal queue program's name (in several messages) are in no message of this branch. Erik Scott wrote 8 of the 17, so the commit carries a `Co-authored-by` line with the name and address that `origin/main`'s history already shows for that author.
- `ac1bb1e3`: the same five files as the 1.0.164 prepare commit, with the same shape: `Cargo.toml` (7 lines), `Cargo.lock` (7), `package.json` (1), `server.json` (2), and the `## 1.0.165` section in `CHANGELOG.md`.

## Gate, on the head `ac1bb1e3`

Every cargo command was typed as `contextstream-mcp run --tool check -- cargo ...`.

| Command | Where | Result |
|---|---|---|
| `cargo fmt --all -- --check` | remote | exit 0, `[ran remotely: 5.1 s]` (again after the resume: `[ran remotely: 4.7 s]`) |
| `cargo clippy --workspace --all-targets -- -D warnings` | remote | exit 0, no warning, `[ran remotely: 86.4 s]` |
| `cargo test --workspace` | remote | exit 0, 100 result lines, **6,512 passed, 0 failed, 30 ignored**, `[ran remotely: 446.2 s]` |
| `cargo test --locked --workspace --all-targets` (the form `scripts/release/gate.sh` uses) | remote | exit 0, 94 result lines, 6,512 passed, 0 failed, 29 ignored, `[ran remotely: 333.9 s]`. `--locked` proves the hand-edited `Cargo.lock` |
| `cargo test -p mcp-server --test prompt_hook_deadline --test stop_hook_deadline --test tool_hook_block_deadline --test tool_hook_deadline --test tool_hook_rewrite_deadline --test tool_hook_undecided_deadline` | remote | exit 0, `[ran remotely: 99.8 s]`: 26, 3, 11, 23 and 3 passed; `tool_hook_undecided_deadline` 0 passed, 4 ignored (the reviewer's open decision) |
| `cargo test -p mcp-server --test tool_hook_compliance_events --test hosted_run --test remote_checks --test no_cloud_provider_names` | remote | exit 0, `[ran remotely: 4.1 s]`: `hosted_run` 19 passed, `remote_checks` 5, `no_cloud_provider_names` 1, `tool_hook_compliance_events` 0 passed, 1 ignored |
| `cargo build --locked --package mcp-server --bin contextstream-mcp` | **HERE** (see "What went wrong") | exit 0, 1 min 25 s |
| `python3 .github/scripts/account_connection_smoke.py target/debug/contextstream-mcp` | here | 9 tests OK; the binary reports `contextstream-mcp 1.0.165` |
| `python3 .github/scripts/public_boundary.py .` | here | `Public boundary verified for v1.0.165.` |
| `python3 -m unittest discover -s .github/scripts -p 'test_*.py'` | here | 40 tests OK (`test_public_boundary` 9, `test_release_contract` 19, `test_workflows` 5, `test_dco_check` 6, `test_delivery_fixtures`) |
| `python3 .github/scripts/release_contract.py metadata .` and `resolve-version . push refs/tags/v1.0.165` | here | `1.0.165`, `1.0.165` |
| `python3 -m unittest discover -s scripts/release -p 'test_*.py'` | here | 91 tests OK (1 skipped) |
| `bash -n scripts/release/build.sh scripts/release/gate.sh` | here | exit 0 |
| `testing/adoption` unit tests | here | 14 tests OK |
| `testing/grounding/test_qualify.py` | here | 18 tests OK |
| `npm test` | remote | 7 pass, 0 fail, `[ran remotely: 2.0 s]` |
| `cargo-audit audit --deny warnings` (the gate's pinned 0.22.2, sha256 checked as `gate.sh` does) | here, no build | exit 0: 1,640 advisories loaded, 400 crates scanned, nothing found |
| `cargo deny --locked check` | **not run** | see "Could not do" |

### The boundary over the commit messages

`git log --format=%B origin/main..HEAD` (78 lines), checked four ways:

- by the public-boundary script's own patterns (`FORBIDDEN_SOURCE_PATTERNS` and its UUID rule, loaded from the script): clean;
- by a list of my own (the internal queue program, the private crate, the private API crate, the internal run tools, machine paths, `result.md`/`STATUS.md`, review labels such as "review 3" or "M2", take-back, "run tests here"): clean. As a control the same check over the 17 source messages of the queue-wrapper branch flags them 17 times;
- by the provider names of `no_cloud_provider_names.rs`: none;
- and by reading them.

The same checks over the 1.0.165 CHANGELOG section: clean.

## The CHANGELOG entry, in full

## 1.0.165

- **Claude Code and Cursor: the tool-call hook now answers within its own time limit (`CONTEXTSTREAM_PRE_TOOL_HOOK_BUDGET_MS`, default 3000 ms, 500–4500), so the editor no longer reports a timed-out hook.** A push, PR or team-memory block the verification gate decides is always the answer.
  - Claude Code and Cursor: the tool hook never answers allow for a call its own rules block (the init gate, the plan checks, the handoff-file and auto-memory guards, the index warm-up stop). Its deadline starts only once those rules have decided, so until then a call waits as in 1.0.164, up to the client's own limit: every Claude Code shell line until the remote-check routing has read its settings, every MCP call until the init gate's state is read, every file write until Claude's settings are read, and Glob or Explore until the index status is read.
  - Claude Code: a shell line the remote-check routing hands to `contextstream-mcp run` is never answered by the tool hook's deadline; the hook waits for the routing's decision, as before.
  - Hooks: once a hook's deadline has printed its answer, the process ends only after that answer's records are made, so a notice it showed is not shown again.
- **Hook time limits count from the hook process's start, so a slow start no longer pushes an answer past the editor's limit.**
  - macOS and Windows: the prompt and tool hooks' default time limit is 2 s (3 s on Linux), and the stop hook's is 1 s shorter, because the time before the hook's program starts is not counted there. A limit you set is kept, and counts from when the program starts there.
- **A coordination notice, tip, reminder, edit safety card, grounding reminder or ContextAgents suggestion counts as shown only once an answer that carries it has been printed.** Cursor's tool-call answers, which cannot carry text, no longer use them up.
- **Opt-in coaching: a turn whose send failed (a gateway error, a timeout) is sent again unchanged with the next prompt.**
- **`prompt-state.json` and `grounding-state.json` are replaced atomically, and leftover temporary copies of hook state files are cleaned up.**
- **Gemini CLI: the session-start text is no longer lost when the prompt's answer cannot be printed.**
- **The prompt hook with its least budget (500 ms) still fetches context, and lets go of the editor's output as soon as its answer is printed.**
- **A check behind a local queue wrapper is routed as the check it runs, for the wrappers you name in `CONTEXTSTREAM_QUEUE_WRAPPERS`.** On a shared machine where heavy jobs wait for a slot (`queue-slot cargo test …`), list the wrapper (comma-separated program names; none by default). Where it is a program on `PATH`, the check goes to the hosted runner as `cargo test …`. Wherever it runs here, it runs as typed and waits for its slot. With the variable unset, every command is handled exactly as in 1.0.164. Set it where both your editor's hooks and your shell see it.
  - Names use ASCII letters, digits, `.`, `_` and `-`; other entries are ignored. So is an entry that names `env`, `timeout`, a shell, `sudo` or another program that runs as another user, or `xargs`: none of them is a queue wrapper.

Where the words come from:

- The tool hook: the author's lines from the `result.md` files of `fix/hook-deadline-3` (seven lines) and `fix/hook-deadline-4` (four lines), unchanged in wording except for the reviewer's two changes: "A limit you set is kept, and counts from when the program starts there." and the line about blocks replaced by the reviewer's text, verbatim (the cost the release accepts). The label "(Review 3's M1)" in front of one author line is dropped. Neither branch touches `CHANGELOG.md`.
- The queue wrappers: the reviewed branch has no CHANGELOG words of its own. The bullet is the line the review of the round before it wrote (`review/run-queue-wrappers-opt-in`, "CHANGELOG (release after 1.0.164)"), and its sub-bullet, on the names the list refuses, is taken from the README row the reviewed branch adds.
- Nothing about take-back or "run tests here".
- The form follows the file: a bold lead sentence, sub-bullets below. Each bullet is one line.

## What went wrong (mine)

- **One debug build ran on this machine.** `contextstream-mcp run --tool check -- cargo build --locked --package mcp-server --bin contextstream-mcp` answered "running it here instead (this gateway does not run that command (a cargo command that is not a check))" and built here: 1 min 25 s, 8 jobs, 2.9 GB in my checkout's `target/`. I had piped the output through `tail`, so I saw the missing `[ran remotely: N s]` line only after it had finished. Through `run --tool check`, `cargo build` always runs here; it should be typed bare, or left to the release run. I used the binary for the gate's smoke (9 tests OK) and then removed `target/`.
- `cargo audit` and `cargo deny` through the client also fell back to this machine and ended at once with "no such command" (nothing was built).

## Could not do

- **`cargo deny --locked check`.** The remote runner does not take it, and here it needs the local toolchain to resolve the workspace, which I did not use for it. What stands in for it: `Cargo.lock` differs from 1.0.164's only in the seven workspace versions, `deny.toml` is unchanged, and the audit of today's advisories is clean. The release run's own gate runs it before anything is published.
- macOS and Windows, and the real editors: nothing here can run them (as the reviews say).
- Publishing, the tag and the release run: not mine.

## Notes for the orchestrator

1. **The tree names the internal queue program on purpose**, in two tests of the reviewed branch (`crates/mcp-client/src/check_routing.rs` 1119 to 1128 and `crates/mcp-server/tests/hosted_run.rs` 673 to 687: "a real wrapper's name, used here on purpose"), 9 lines. The boundary script does not refuse it and the tree rule forbids me to change it. If that name must not be on main, it is a change for the branch's author before the landing; the tests would read the same with any other program name.
2. **The author's lead line still says "so the editor no longer reports a timed-out hook"**, and the line under it states when a call still waits up to the client's own limit. I kept both as told. If the lead should not promise more than the second line allows, it is a wording change for you to make.
3. **"Hook time limits count from the hook process's start"** is true on Linux; on macOS and Windows they count from when the program starts. The sub-bullet under it says so. Kept as the author wrote it.
4. Five ignored tests land with this branch and carry their reasons in the `#[ignore]` text ("review 4, hunt 1(b) ...", "review 4, hunt 4 ..."). They are the reviewer's, kept as told.
5. Operator step that this release needs and that is not in this repository: the agents' machines must set `CONTEXTSTREAM_QUEUE_WRAPPERS` to their queue program **before** the client is updated, or lines behind it keep running locally (the runbook is in the `result.md` of `review/run-queue-wrappers-opt-in`). Undo: remove the variable.
6. Known and left for a later round, as the brief says: the two state writes that run before the deadline, the run-progress lock, the hook's compliance events never reaching the API, and the bounded block.
7. The resume message asked for a committed status file, and the brief says this file is not committed and never lands. So this file is committed on a branch of its own, `release/1.0.165-prep-status` (one commit, no parent, this file only), and not on `release/1.0.165-prep`. Delete that branch if it is not wanted.

## Runbook (nothing here needs credentials from me; the release itself is the orchestrator's)

1. Check the branch: `git fetch origin && git diff --stat $(git merge-tree --write-tree 0b2e8743 21a9ba39) ac1bb1e3~1` prints nothing; `git rev-list --merges --count origin/main..ac1bb1e3` prints `0`.
2. Land `release/1.0.165-prep` on `main` as a fast-forward (three commits; `main` refuses merge commits). Expected: `main` at `ac1bb1e3`. If `main` moved first, rebase the three commits onto it; the tree rule then has to be checked again against the new `main`.
3. Start the release run from the release tooling, on `main`, mode `dry-run`, then mode `release` (docs/release.md). Expected at the end: `https://mcp.contextstream.io/health` reports 1.0.165.
4. Undo: before the release run starts, nothing is published, so `main` can be put back by a revert of the three commits. After it, a public artifact is never replaced: fix forward with 1.0.166.
