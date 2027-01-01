# Supported clients

`contextstream-mcp setup` detects the clients installed on your machine, writes
each one's MCP config and project rules, installs hooks where the client has
them, and checks the result with `doctor`. To choose clients yourself, pass
their ids:

```bash
contextstream-mcp setup --editors=kimi,qwen,zed
```

<!-- BEGIN GENERATED: contextstream-mcp clients --format markdown -->
| Client | `--editors` id | MCP config | Project config | Project rules | Hooks |
|---|---|---|---|---|---|
| Claude Code | `claude` | `~/.claude.json` | `.mcp.json` | `.claude/rules/contextstream.md` | yes |
| Cursor | `cursor` | `~/.cursor/mcp.json` | `.cursor/mcp.json` | `.cursor/rules/contextstream.mdc` | yes |
| Windsurf | `windsurf` | `~/.codeium/windsurf/mcp_config.json` | — | `.windsurf/rules/contextstream.md` | yes |
| GitHub Copilot (VS Code) | `copilot` | `<VS Code user dir>/mcp.json` | `.vscode/mcp.json` | `.github/copilot-instructions.md` | — |
| Cline (VS Code) | `cline` | `<VS Code user dir>/settings.json` | — | `.clinerules` | yes |
| Kilo Code | `kilo` | `~/.config/kilo/kilo.jsonc` | `kilo.jsonc` | `.kilo/rules/contextstream.md` | — |
| Roo Code (VS Code) — discontinued; use Cline (VS Code) | `roo` | `<VS Code user dir>/settings.json` | `.roo/mcp.json` | `.roo/rules/contextstream.md` | yes |
| OpenAI Codex CLI | `codex` | `~/.codex/config.toml` | — | `AGENTS.md` | yes |
| Aider | `aider` | rules only | — | `.aider.conf.yml` | — |
| Antigravity | `antigravity` | `~/.gemini/config/mcp_config.json` | `.agents/mcp_config.json` | `GEMINI.md` | — |
| OpenCode CLI | `opencode` | `~/.config/opencode/opencode.json` | `opencode.json` | `AGENTS.md` | — |
| Muse Code | `muse` | `~/.config/muse/settings.json` | — | `AGENTS.md` | — |
| Kimi Code CLI | `kimi` | `~/.kimi-code/mcp.json` | `.kimi-code/mcp.json` | `AGENTS.md` | yes |
| ZCode | `zcode` | `~/.zcode/cli/config.json` | `.zcode/config.json` | `AGENTS.md` | — |
| Qwen Code | `qwen` | `~/.qwen/settings.json` | `.qwen/settings.json` | `QWEN.md` | yes |
| Gemini CLI | `gemini` | `~/.gemini/settings.json` | `.gemini/settings.json` | `GEMINI.md` | yes |
| Zed | `zed` | `~/.config/zed/settings.json` | `.zed/settings.json` | `AGENTS.md` | — |
| Claude Desktop | `claude-desktop` | `<Claude config dir>/claude_desktop_config.json` | — | — | — |
| GitHub Copilot CLI | `copilot-cli` | `~/.copilot/mcp-config.json` | — | `AGENTS.md` | yes |
| Factory Droid | `droid` | `~/.factory/mcp.json` | `.factory/mcp.json` | `AGENTS.md` | yes |
| Amp | `amp` | `~/.config/amp/settings.json` | — | `AGENTS.md` | — |
| Crush | `crush` | `~/.config/crush/crush.json` | — | `AGENTS.md` | — |
<!-- END GENERATED -->

For Antigravity (the desktop app and `agy`), setup also installs a ContextStream
plugin in `~/.gemini/config/plugins/contextstream`. It holds compact always-on
rules (`rules/AGENTS.md`), the full reference as the `contextstream` skill, and
hooks that remind the agent to call `init`/`context` and to search ContextStream
before its own grep and find. Antigravity shows it under its plugins
(`agy plugin list`); `doctor` reports whether it is installed and on.

Setup writes the full ContextStream rules into each client's global rules file
(for example `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md` or `~/.gemini/GEMINI.md`),
which the client loads in every session. Claude Code, Codex and Gemini CLI load
that file beside a project's own rules file, so for them the project's file holds
only the project's workspace and project, and a session in the project reads the
rules once. The project's file keeps the full rules when a client on the machine
that reads it would not get them from a global file: another client sharing
`AGENTS.md`, or `CLAUDE_CONFIG_DIR` or `CODEX_HOME` pointing elsewhere. If your
project's rules file is committed and teammates use it without running
ContextStream setup themselves, run `setup` or `update-rules` with
`CONTEXTSTREAM_PROJECT_RULES=full` to keep the full rules in it.

A machine's rules stay where they are. When the global rules file of a client
set up on the machine holds no ContextStream block (someone took it out, so the
project files carry the rules), `update`, `update-rules` and `setup` leave it
that way and keep the full rules in the project's file, rather than loading them
twice. To move them back into the global file, run
`CONTEXTSTREAM_PROJECT_RULES=header contextstream-mcp update-rules --scope=all`
in each set-up project. Each rules write says which form it gave a project's
file and why. `update` run outside a set-up project refreshes only the global
files, and says so.

`<VS Code user dir>` is `~/.config/Code/User` on Linux,
`~/Library/Application Support/Code/User` on macOS, and `%APPDATA%\Code\User` on
Windows. `<Claude config dir>` is `~/.config/Claude`,
`~/Library/Application Support/Claude`, or `%APPDATA%\Claude`.

The same catalog, including the exact entry setup writes for each client, is
available as JSON from any installed version:

```bash
contextstream-mcp clients --format json
npx -y @contextstream/mcp-server@latest clients --format json
```

## Where ContextStream is on

ContextStream is on in every folder, or only in your projects: folders linked
to a project, and folders you turn on with `contextstream-mcp on`. The first
`setup` on a machine asks which (`setup --active projects|everywhere` answers
for scripts) and offers your account's choice, else only in your projects. A
machine set up before keeps its setting, and is told once that it can switch
with `contextstream-mcp configure --active projects`. `contextstream-mcp off`
turns ContextStream off in one folder, `contextstream-mcp where` says why it is
on or off in a folder, and `contextstream-mcp doctor` shows the setting, the
folders turned off, and what off means in each of your editors.

What ContextStream leaves in a session in a folder where it is off depends on
the client, because not every client can tell ContextStream which folder it is
in. **Absent**: no ContextStream tools and nothing added, and the rules are not
there or tell the agent to do nothing without a hook's sign. **Silent**:
nothing added and every call refused, though the tools may still be listed.
**Per project only**: only folders that are on have it. Anything else says what
still shows. The table follows from the client descriptors and the hosted entry
setup writes by default; a client marked "not tested" has not been run against
it.

<!-- BEGIN GENERATED: off-folder table (contextstream-mcp doctor) -->
| Client | Hooks | Rules | Tools | How | Only in my projects | Everywhere, a folder turned off | Tested with the real client |
|---|---|---|---|---|---|---|---|
| Claude Code | Silent | Global block loads, inert without a hook's sign | Absent | connect header (`hook mcp-headers`); tool-call hook refuses the call | Absent | Absent | Claude Code 2.1.352 |
| Cursor | Silent | Only in folders that are on | Listed; calls refused | tool-call hook refuses the call | Silent | Silent | not tested |
| Windsurf | Silent | Only in folders that are on; under `everywhere`: global block loads | Listed; calls refused | tool-call hook refuses the call | Silent | Rules still load; calls refused | not tested |
| GitHub Copilot (VS Code) | None | Only in folders that are on | Listed and usable | nothing | Tools listed and usable | Tools listed and usable | not tested |
| Cline (VS Code) | Silent | Only in folders that are on; under `everywhere`: global block loads | Listed; calls refused | tool-call hook refuses the call | Silent | Rules still load; calls refused | not tested |
| Kilo Code | None | Only in folders that are on; under `everywhere`: global block loads | Listed and usable | nothing | Tools listed and usable | Rules still load; tools listed and usable | not tested |
| Roo Code (VS Code) | Silent | Only in folders that are on; under `everywhere`: global block loads | Listed; calls refused | tool-call hook refuses the call | Silent | Rules still load; calls refused | not tested |
| OpenAI Codex CLI | Silent | Only in folders that are on; under `everywhere`: global block loads | Absent | relay (`contextstream-mcp relay`) | Absent | Rules still load; no tools | Codex 0.177.4 |
| Aider | None | Only in folders that are on; under `everywhere`: global block loads | None | no tools (rules only) | Per project only | Rules still load | not tested |
| Antigravity | Silent | Only in folders that are on; under `everywhere`: global block loads | Absent | relay (`contextstream-mcp relay`); tool-call hook refuses the call | Absent | Rules still load; no tools | agy 1.6.0 |
| OpenCode CLI | None | Only in folders that are on; under `everywhere`: global block loads | Listed and usable | nothing | Tools listed and usable | Rules still load; tools listed and usable | not tested |
| Muse Code | None | Only in folders that are on | Listed and usable | nothing | Tools listed and usable | Tools listed and usable | not tested |
| Kimi Code CLI | Silent | Only in folders that are on; under `everywhere`: global block loads | Listed and usable | nothing | Tools listed and usable | Rules still load; tools listed and usable | not tested |
| ZCode | None | Only in folders that are on; under `everywhere`: global block loads | Listed and usable | nothing | Tools listed and usable | Rules still load; tools listed and usable | not tested |
| Qwen Code | Silent | Global block loads, inert without a hook's sign | Listed and usable | nothing | Tools listed and usable | Tools listed and usable | not tested |
| Gemini CLI | Silent | Only in folders that are on; under `everywhere`: global block loads | Listed and usable | nothing | Tools listed and usable | Rules still load; tools listed and usable | not tested |
| Zed | None | Only in folders that are on; under `everywhere`: global block loads | Listed and usable | nothing | Tools listed and usable | Rules still load; tools listed and usable | not tested |
| Claude Desktop | None | None | Listed; refused when a call names the folder | local server refuses a call that names the folder | Tools listed; refused when a call names the folder | Tools listed; refused when a call names the folder | not tested |
| GitHub Copilot CLI | Silent | Global block loads, inert without a hook's sign | Listed and usable | nothing | Tools listed and usable | Tools listed and usable | not tested |
| Factory Droid | Silent | Global block loads, inert without a hook's sign | Listed and usable | nothing | Tools listed and usable | Tools listed and usable | not tested |
| Amp | None | Only in folders that are on; under `everywhere`: global block loads | Listed and usable | nothing | Tools listed and usable | Rules still load; tools listed and usable | not tested |
| Crush | None | Only in folders that are on; under `everywhere`: global block loads | Listed and usable | nothing | Tools listed and usable | Rules still load; tools listed and usable | not tested |

- Claude Code: A session that moved into an off folder after it connected still lists the tools; its tool-call hook refuses them.
- OpenAI Codex CLI: Only while its global entry is the relay: setup writes it while this machine uses off by folder (only in your projects, or a folder turned off), and keeps the hosted entry when the key is not in the file.
- Antigravity: The relay also stands in a project's own `.agents/mcp_config.json`, with no key in it (one Git tracks is left as it is). The plugin's skill stays listed. Seen with `agy`; the Antigravity IDE was not run.
- Claude Desktop: It starts its local server outside any project, so the server refuses only a call that names an off folder (`folder_path`).
<!-- END GENERATED: off-folder table -->

On Windows, Claude Code is **Silent**, not Absent. Claude Code runs the connect
command of its user entry in its own config folder (seen on Linux).
ContextStream then finds the session's folder from the Claude Code process, or
from the record the session's start leaves, and it can read neither on Windows.
So the connection says `default`, the hosted tools are listed in every folder,
and in an off folder the tool-call hook refuses each call. Windows was not
tested.

## Add ContextStream with your client's own command

These commands connect the hosted server at `https://mcp.contextstream.io/mcp`
using the API key in `CONTEXTSTREAM_API_KEY`. Create a key at
[contextstream.io/account/api-keys](https://contextstream.io/account/api-keys).
The shell expands the variable, so the key is stored in the client's config.

A hosted connection does not write rules or hooks and does not sync your local
checkout. Use `setup` when you want those.

Tools the ContextStream API defines are also listed over HTTP. The hosted
server lists and calls those the API runs without a stream or an attachment.
Set `CONTEXTSTREAM_HOSTED_TOOLS=off` on the server to turn both off.

| Client | Command |
|---|---|
| Claude Code | `claude mcp add --transport http --scope user contextstream https://mcp.contextstream.io/mcp --header "X-ContextStream-API-Key: $CONTEXTSTREAM_API_KEY"` |
| OpenAI Codex CLI | `codex mcp add contextstream --url https://mcp.contextstream.io/mcp --bearer-token-env-var CONTEXTSTREAM_API_KEY` |
| Gemini CLI | `gemini mcp add --scope user --transport http --header "X-ContextStream-API-Key: $CONTEXTSTREAM_API_KEY" contextstream https://mcp.contextstream.io/mcp` |
| Qwen Code | `qwen mcp add --scope user --transport http --header "X-ContextStream-API-Key: $CONTEXTSTREAM_API_KEY" contextstream https://mcp.contextstream.io/mcp` |
| GitHub Copilot CLI | `copilot mcp add --transport http --header "X-ContextStream-API-Key: $CONTEXTSTREAM_API_KEY" contextstream https://mcp.contextstream.io/mcp` |
| Factory Droid | `droid mcp add contextstream https://mcp.contextstream.io/mcp --type http --header "X-ContextStream-API-Key: $CONTEXTSTREAM_API_KEY"` |

Codex reads the key from the environment each time it starts, instead of
storing it.

## Remote checks and verification hooks

Use a local MCP connection to run `check` or `verify` against your checkout.
Each call names the folder it is about: `cwd`, the absolute path of the folder
the agent works in. That may be another checkout than the one the session
started in, such as a git worktree. The checkout around the folder is the one
that is checked, `check` runs its command in that folder, and the last line of
the answer names it: `[checkout: /home/you/shop-fix, in web]`.

When a call names no folder, its command runs from the root of a checkout, and
which one depends on the client:

- Codex says beside every call which folder it works in. The checkout around
  that folder is the one.
- A call from Claude Code is not run. The answer asks for the folder, since the
  session, or an agent it started, may have moved into a worktree.
- For any other client it is the session's checkout, unless the repository has
  another one on this machine. Then the answer asks for the folder.

Coding agents get the answer as text. Other MCP clients also get it as fields
in `structuredContent`. Those of `check` are `ran`, `exit`, `checkout` and more,
and `reason` when the command did not run.

You can also run a supported command with `contextstream-mcp run -- <command>`
from the checkout, including when your editor uses the hosted MCP connection.
Claude Code's managed Bash hook can route matching shell commands this way.
Several words after `--` are the words of one command and keep their text. To
use a pipe, `&&` or another shell operator, put the whole line in quotes:
`contextstream-mcp run -- 'npm run lint && npm test'`.

If the connection breaks while a check runs remotely, `run` prints
`contextstream: the connection to the remote run broke; joining the run again`
and continues the output where it stopped. The MCP `check` tool does the
same and reports that line as progress. If the run can't be joined, `run`
ends with exit status 1 and
`contextstream: the remote run ended without a result (...)`. The
parentheses say how the stream ended (cut with no closing exchange, or closed
by the service with its close code and reason), how many seconds into the
call, and why the run was not joined again. If no output had been shown yet,
`run` runs the command locally instead, as it does for any check the
service did not run. Ctrl-C stops the remote run at once.

`run` keeps a check on your machine when that was fast there, and says nothing
about it. `contextstream-mcp -v run -- <command>` says why a command runs
locally, for example
`contextstream: running it here: its last run took 3.1 s here`. The times are
in `~/.contextstream/check-times.json`, for each checkout and the folder in it
that the check runs in: `npm test` in two packages is two checks. A check typed
after a `cd` is the checkout's it runs in, not your session's:
`cd ../other && npx tsc --noEmit` is judged by what is known of `../other`. In a
checkout with no time for a check or one like it, such as a new worktree, the
times of the repository's other checkouts count: a check that took more than 20
seconds in one of them runs remotely from the start. A run in a worktree that
you have removed since counts until the same check runs again in another
checkout. A local run that ends within 20 seconds with 75, 78, 126 or 127 leaves
no time: a wrapper turned the command away or its program wasn't found, so how
long that took says nothing about the check.

Some checks can't work remotely: the service doesn't take the command as it is
written, or a test needs what only your machine has, such as a database on
`localhost`, the network or a variable you have set. Such a check runs on your
machine, and `run` remembers it for a day, so it isn't sent again each time.
The line before the first local run says so:
`contextstream: running it here instead (...); for the next day it runs here right away`.
When the command ran there and the run didn't count, the repository's other
checkouts go by it too, also worktrees you make later. When it was turned away
without a run, each of them asks once for itself: the reason may be a file that
only one of them has. One run that doesn't count says less when others did
within the last week: `run` may then send the command once more first, and a
checkout that had such a run of its own isn't held back by the others. A busy
machine or one that ran out of memory is no reason to stay: the next call asks
again. So does `--remote-only`, whatever is remembered. If you name a tool with
`--tool` that isn't the one `run` would choose for the command, that tool is
asked each time too.

A build that runs remotely leaves its files there. Its output and exit status
come back, `dist/` doesn't, and the last line says so:
`[ran remotely: 5.0 s; the files it built are there, not here: to have them
here, put CONTEXTSTREAM_HOSTED_TOOLS=off in front of the command]`. A
Playwright suite and a run with `--coverage` say the same of their report.

Claude Code's hook reads the whole line before it hands a build over. When
something on the line may use the build's files, or clears the way for them,
the build stays on your machine, and so do the checks after it that may read
them. That is the case for `npm run build && npm run deploy`,
`npm run build; ls dist` and `rm -rf dist && npm run build`. In doubt the line
runs as you typed it. When nothing on the line needs the files here, the build
and those checks run remotely together, also a test that is quick on your
machine: on `npm run build; npm test` the tests find what the build made. A
suite whose pictures or report the line looks at, such as
`npx playwright test; ls test-results`, stays on your machine as well. Builds
and tests that you type as separate commands are judged one by one, and a test
that the runner sends back runs here without the files of a build that ran
there.

Use `contextstream-mcp run --remote-only -- <command>` on a machine that must
not do the work, such as a small or a shared one. The command never runs
there. Your account's hosted tool is asked whatever times are kept, and how the
command ended remotely is how `run` ends: with 0 for a pass, and with the
command's own status for a failure. That holds where the host has a doubt about
the run too, and the last line then says so: a failure may be the host's own
fault, and a pass may have skipped tests that need what the host lacks, such as
a variable you have set or a service on your machine.

Put the flag before the command, as above. Anywhere later it is one of the
command's own words, and the command can run on your machine. The flag needs
client 1.0.206 or newer. An older client takes it for the command, and fails
without running anything.

Without a result, `run --remote-only` exits with status 78 and says why. A
command can end with 78 itself. The last line on stderr tells the two apart:

- `[ran remotely: ...]`, or `[built remotely: ...; ran here: ...]` with
  `--tests-here` (`[built remotely: ...; not run (--no-run)]` where none was to
  run): the status is the command's own.
- `contextstream: not run: ...`: no output of a remote run was shown. Remote
  checks are off, no account is set up, no hosted tool takes the command, the
  account is out of credits, or the service declined the command, ended it early
  or couldn't be reached. With `--tests-here` it can also mean that the tests
  were built remotely and need a library that your machine doesn't have.
- `contextstream: no result: ...`: the command ran remotely, or may have. The
  connection broke and the run couldn't be joined again, so its outcome isn't
  known. Or the service ended the run, or the remote machine could not vouch
  for it, so the output you saw doesn't count. With `--tests-here` it can also
  mean that the tests were built remotely and didn't come back, or can't run on
  your machine. The line says which.

A check you have run before can go straight to the hosted runner on a session
grant, without asking the API. `contextstream-mcp run` and the local MCP
server's `check` tool both use it. A check goes on a session when two things
are on hand: the grant of the workspace the check is made in, and what the
API made of the same call before (the same caller, command and arguments,
workspace, folder and checkout). Otherwise it runs as before, with a one-call
token and a connection of its own, and what the API makes of the call is kept
for 15 minutes. A grant is for one caller, one workspace and one repository:
a check in another workspace never runs on it.

Both are kept in `~/.contextstream/session-grants/`, so a later `run` finds
them. On Linux and macOS the folder must be yours alone (0700): one that
anybody else could reach is closed to them and emptied before it is written
to, and a file is read only if it is a plain file that is yours alone (0600).
On Windows none of that is checked or set: the folder and its files have the
permissions your user profile gives them. `docs/data-handling.md` says what
each file holds and which of it is sent. A repeated `run`
with both on disk and a minute or more left of the grant opens one session
with the grant (never your API key), sends the command as one stream, ends
the session, and makes no request to the API. The MCP server keeps its
session for the workspace's later checks and closes it after 50 seconds
without one. A grant is used only at the service the API named for the
call's own stream. Several `run` processes can use one workspace at once; a
missing or damaged file counts as nothing kept.

The API is never asked for a grant in front of a check. It is asked beside a
check that runs as before, on a task the check doesn't wait for, and only
when no usable grant is on hand and the API hasn't said that there is none.
Session grants are off until the API enables them for your account: it
answers 403, which is kept for 10 minutes, and no process asks again
meanwhile. A refusal for credit or for too many calls is kept for 1 minute.

A check that went on a session is made again, once and as before, only when
the runner itself says it ran nothing: it closed the session because the
grant is over (close code 4002) or refused (1008), or it refused the call (a
result that did not run, with exit 2). The same holds when the session did
not open within 3 seconds, or closed before the call was sent. When a session
closes in any other way after the call was sent, the call may have run and is
not sent again: it ends as a check ends when its own connection closes, as
described above. After a session that was refused, did not open, or closed in
any way but 4002, the workspace's checks run as before for 10 minutes. A
failing check that ran on a session comes back as the runner made it, without
the failure context the API adds from the call's record; everything else a
check shows and returns is the same either way. `run --tests-here`,
speculative checks, `:prepare`, checks that belong to a verification trace
and the hosted MCP connection don't use a session. Set
`CONTEXTSTREAM_SESSION_GRANT=off` to turn it off: no grant is asked for,
nothing is kept in `~/.contextstream/session-grants/`, and every check has a
token and a connection of its own.

Tests that need services running on your machine, such as a database in
Docker, can be compiled remotely and run here:
`contextstream-mcp run --tests-here -- cargo test -p api -- --nocapture`.
The line must be one `cargo test` (or `cargo +toolchain test`, after any
`NAME=value` words) with no `cd` in front and no pipe, redirection or
substitution; run it from the folder it's for. The hosted
runner compiles cargo's part with `--no-run`, and its output prints as it
arrives. The test executables then come back to `target/take-back/` in your
checkout, each checked against its SHA-256, and run here one after the other:
from their package's folder, with the arguments after `--`, the line's
variables and `CARGO_MANIFEST_DIR`. The last line names both halves, for
example `[built remotely: 41.0 s; ran here: 12.3 s]`. It is always
`target/take-back/` under the checkout's root: `CARGO_TARGET_DIR` doesn't
move it. Two runs in one checkout take turns.

An executable already in `target/take-back/` isn't sent again, as long as it is
one of the 64 used last. So you can test several packages in turn. Each run that
brings executables removes the others that no run used for a week, those that
aren't among the 64 used last, and the oldest when the folder holds more than
2 GB.

Each executable's SHA-256 arrives on the same stream as its bytes. The check
shows that the transfer is whole and that the file is the one the service
announced. It says nothing about whether the service itself can be trusted:
running these executables trusts the hosted runner as running any other
build output from it does.

`run` creates `target/take-back/` for your user alone (mode 0700) and puts a
`.gitignore` in it, so Git and checkout snapshots leave the executables out
even where nothing ignores `target`. It won't use the folder if it's a
symlink, belongs to another user, or can be written by its group or by
others; it says so and runs the line here. A `target` that is itself a
symlink is followed, and the folder it leads to must pass the same checks.
Each stream is decompressed in a separate process, so a stream the decoder
can't handle ends that process and not `run`.

A test executable carries the path its checkout had where it was compiled.
When that isn't your checkout's path, `run` starts each executable in a user
and mount namespace of its own, in which your checkout appears at that path;
no other process sees it. That fails if the kernel doesn't allow it, or if the
path would hide your checkout, your home folder, the temporary folder or the
place a symlinked `target` keeps `take-back/` in. The runner says the path
before it compiles, so `run` then stops it there and nothing is built. It says
how an administrator can have that path lead to your checkout, then runs the
line here. Your worktrees of one repository can all have the same path on the
runner. Such a link then serves one of them at a time, and `run` says where it
leads now. It keeps the path for 7 days in
`target/take-back/.built-at`, so the next run says this without asking the
runner. The path can change: remove that file, and the next run asks for it
again.

With `--no-run` among cargo's arguments, the executables come back and none is
run, also where they couldn't run by themselves:
`contextstream-mcp run --tests-here -- cargo test -p api --no-run`. `run`
prints the command that starts each one as cargo would, with the line's
variables and the arguments after `--`. Where the path they were built at
doesn't lead to your checkout, a test that reads a file through
`env!("CARGO_MANIFEST_DIR")` fails. If it leads to another checkout, the test
reads that one's file, and its result says nothing about yours. `run` tells you
which of the two it is.

`--tests-here` needs Linux on x86_64 or aarch64 with glibc, and an account
that may take test executables back. Otherwise, or when any step on the way
fails, `run` prints why and runs the line here as typed. A stream that's cut
or can't be decompressed, an executable that doesn't match its SHA-256 and
a call that names one executable twice are asked for once more first, and
nothing from such a call runs. Two cases don't fall back. When cargo fails
remotely, its output and exit status are the result. When an executable
needs a shared library this machine doesn't have, nothing runs: `run` lists
the missing libraries and exits with status 75. With `--remote-only` as well,
the executables still run here, but the line itself never does: every case
that would run it here, and a missing library, exits with status 78.
Doctests, nextest, and tests that read `OUT_DIR` or a `CARGO_BIN_EXE_*` path
at run time aren't supported: those paths lead into your local `target/`,
where the files are missing or left over from an earlier local build.

The managed session-start hooks in Claude Code, Cursor, Codex, Factory Droid,
Qwen Code, Gemini CLI, Copilot CLI and Kimi Code can send `:prepare` in the
background. The managed prompt hooks can too, with a person's message after a
break, so a machine that paused meanwhile is waking before the agent's first
check: only in a checkout the hosted runner ran a command for in the last 7
days, when nothing has used the machine for 10 minutes, and at most once per
hosted run (twice for a hosted run from before the computer's clock was set
back by more than 10 minutes). The prompt hook's answer is never later for it:
the wake's local reads run on a thread the hook does not wait for, which
starts with its context request and can run past the answer, and a wake whose
reads have not finished when the hook ends is skipped for that message. On a
file system that holds a read or write in the kernel, such as some FUSE mounts, the
hook's process, though not its answer, can stay until it returns. With
speculative checks on, a managed post-tool hook can also schedule checks after
it sees a successful supported edit. A save that the hook doesn't observe
won't schedule a check. Codex's managed hooks give a session its context at
its start and with each message, show notices and, when turned on, report live
progress; Codex runs each only after you approve it (`/hooks`). None of them
sends a command to the hosted runner: use the local MCP tool or the shell
command for explicit checks in Codex. The same holds for the two managed hooks
of Factory Droid, Qwen Code, Gemini CLI, Copilot CLI and Kimi Code, which give
a session its context at its start and with each message. Gemini CLI runs them
only in a folder you have trusted, Kimi Code passes their text on from version
2.9.0, and Copilot CLI the per-message text from 1.0.65.

When a verification gate is enabled, the managed pre-tool hooks can check
`git push`, `gh pr create`, `progress` reports marked `completed`, and
`entity` ticket updates to `resolved` or `closed`. These checks apply to the
calls the hook sees. Git's separate `pre-push` hook can block a push from any
editor or a terminal. It checks the committed trees Git is sending. Setup
installs it where Git capture is enabled. To refresh the managed Git hooks
in an existing checkout, run `contextstream-mcp git-hooks` there. It
preserves any existing user hooks. When a receipt is missing, the gate
reports the check to run before you retry.

Set the policy through `GET` and `PUT /api/v1/mcp/hosted-tools/gate-policy`.
Include `workspace_id`, `project_id` or both. Use query parameters for reads
and a JSON body for writes. A project policy can override its workspace's. Set
`require_verified_tree_before_push`, `require_verified_tree_before_pr` or
`require_verified_tree_before_complete` to turn on a gate. The policy can
set `required_command_families` and change the receipt age limit with
`receipt_ttl_secs`, which defaults to 24 hours.

[What remote checks and verification send](data-handling.md#remote-checks-and-verification).

## One-click install

VS Code asks for your API key when it first starts the server and keeps it in
its secret storage:

- [Install in VS Code](https://insiders.vscode.dev/redirect/mcp/install?name=contextstream&inputs=%5B%7B%22id%22%3A%22contextstream_api_key%22%2C%22type%22%3A%22promptString%22%2C%22description%22%3A%22ContextStream%20API%20key%22%2C%22password%22%3Atrue%7D%5D&config=%7B%22type%22%3A%22http%22%2C%22url%22%3A%22https%3A%2F%2Fmcp.contextstream.io%2Fmcp%22%2C%22headers%22%3A%7B%22X-ContextStream-API-Key%22%3A%22%24%7Binput%3Acontextstream_api_key%7D%22%7D%7D)
- [Install in VS Code Insiders](https://insiders.vscode.dev/redirect/mcp/install?name=contextstream&inputs=%5B%7B%22id%22%3A%22contextstream_api_key%22%2C%22type%22%3A%22promptString%22%2C%22description%22%3A%22ContextStream%20API%20key%22%2C%22password%22%3Atrue%7D%5D&config=%7B%22type%22%3A%22http%22%2C%22url%22%3A%22https%3A%2F%2Fmcp.contextstream.io%2Fmcp%22%2C%22headers%22%3A%7B%22X-ContextStream-API-Key%22%3A%22%24%7Binput%3Acontextstream_api_key%7D%22%7D%7D&quality=insiders)

## Kimi, GLM, and other models

ContextStream runs inside the client, so it works with whichever model the
client uses. Set it up for the client you run:

| You run | Setup |
|---|---|
| Kimi Code CLI | `contextstream-mcp setup --editors=kimi` |
| ZCode, Z.ai's GLM agent | `contextstream-mcp setup --editors=zcode` |
| Qwen Code | `contextstream-mcp setup --editors=qwen` |
| Muse Code on Muse Spark | `contextstream-mcp setup --editors=muse` |
| Claude Code on Kimi or GLM | `contextstream-mcp setup --editors=claude` |
| OpenCode or Crush on Kimi, GLM, Qwen, DeepSeek, or MiniMax | `contextstream-mcp setup --editors=opencode` or `--editors=crush` |

To run Claude Code on Kimi or GLM, point it at the provider's
Anthropic-compatible endpoint and put the provider's key in
`ANTHROPIC_AUTH_TOKEN`:

| Model | `ANTHROPIC_BASE_URL` |
|---|---|
| Kimi (Moonshot) | `https://api.moonshot.ai/anthropic` |
| GLM (Z.ai) | `https://api.z.ai/api/anthropic` |

ContextStream's tools, rules, and hooks work the same way on either endpoint.
