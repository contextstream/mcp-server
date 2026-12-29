# Data handling and controls

This document describes the open-source client's network behavior. The setup
wizard summarizes its data controls before writing configuration.

## Defaults

| Flow | Default | Data sent | Control |
|---|---:|---|---|
| Deep project learning | off for new accounts | Context-use and feedback signals in the hosted account, only after separate consent | Account → Privacy; `contextstream-mcp configure --account-learning status` checks state, `--account-learning on` (alias `--deep-learning on`) opens browser consent or prints the URL, and `--account-learning off` withdraws. Interactive `setup` remembers a decline per account locally under `~/.contextstream/account-learning.json`; plain `setup --yes` preserves the current choice |
| MCP transcript exchange saving | on | User/assistant exchanges supplied to `context` when transcript saving applies | `CONTEXTSTREAM_TRANSCRIPTS_ENABLED=false` or `contextstream-mcp configure --transcripts off`. `init` and `context` then say so, and the API keeps no title made from what they carry. For one conversation, tell your agent: see [Saving one conversation or not](#saving-one-conversation-or-not) |
| Searches with your message | on | Each `context` call that is not `fast` also searches with your message: past sessions and memory (`/session/recall`), docs (`/docs`) and decisions (`/memory/decisions`). The last two carry it in the request's address. The API makes no title or transcript from a search | These requests do not say whether transcripts are off. `context` with `mode="fast"` starts none of them |
| Guest trial (only when you choose it) | off | Starting a trial sends a solved proof-of-work challenge, the random installation ID from `~/.contextstream/installation.json`, and the OS family, CPU architecture, server version and editor name (never a hostname, username or path). The guest key and a private guest session (used only to make the one-time link that keeps the work) are saved in `~/.contextstream/credentials.json`; which credit notices were shown is kept in `~/.contextstream/guest-trial.json`. The keep-your-work link carries its one-time secret only in the URL fragment, which browsers never send to a server | Choose another route at setup or in limited mode; `contextstream-mcp upgrade` keeps the work in an account; deleting `credentials.json` ends the trial on this computer |
| Hook transcript saving | on | Supported editor lifecycle exchange payloads, and what a hook's event holds of them: the reply in a stop checkpoint or a failed turn, a subagent's answer (a Plan agent's is saved as a plan), a notification's text, and what a permission request or a failed tool call was given. In all of it, and in everything else the hooks send of what you or an agent wrote (a prompt's task summary, an approved plan, a mirrored doc, a commit's subject), ContextStream keys, access tokens with an issuer's own mark (such as `ghp_`, `sk-ant-`, `npm_` or `xoxb-`), JSON web tokens and private key blocks are replaced by `[redacted-credential]` on this machine, before the text is cut or sent. A password, or a key without such a mark, cannot be told from other text and is not. A command that runs as a hosted check is sent as it is: it has to run | `CONTEXTSTREAM_HOOK_TRANSCRIPTS_ENABLED=false` or `contextstream-mcp configure --hook-transcripts off`. The switch for MCP transcript exchange saving turns this off too, and so does your word about [one conversation](#saving-one-conversation-or-not). A hook's event then says which hook, tool and kind it was. Of a tool call or a turn that failed it says the kind of error, such as `permission`, `timeout` or `exit_1`, and not its text, which can quote what a command printed |
| Coaching turns | off | With each of your messages, the reply before it: the session's id, the turn's number, the message and that reply (at most 16 KiB of each, of which the API reads the first 4,000 characters), and the workspace and project IDs. The API uses them only where [deep project learning](#optional-deep-project-learning) is on for your account; elsewhere it says so, and the hooks send none for a day. It keeps no copy of the two texts. It keeps the general rule that a model draws from a correction of yours and, for each such rule, whether a reply kept it, with a short reason. Until your next message the reply waits in `~/.contextstream/coaching-turns.json` | `CONTEXTSTREAM_COACHING_TURNS=1` turns it on for the hooks. `codex-notify` sends them too where it is installed; `CONTEXTSTREAM_COACHING_TURNS=off` stops both. None is made of a conversation that you said not to save. The switches for saving transcripts do not turn it off: learning has a consent of its own |
| Project indexing | setup-dependent | Files matched after ignore rules, plus index metadata: with each batch, the checkout's credential-free repository identity and fingerprint, branch, commit SHA and time, whether the tree is dirty, and random installation and machine IDs (never a hostname or local path) | Skip indexing; exclude paths with gitignore-style rules in `.contextstream/ignore` (relative to the project root) or in a `.contextignore` in any folder (files excluded after indexing are dropped on the next complete index; local search fallbacks skip them too, and so does the local snapshot refresh of hosted hits, so a checkout's rules also hide hits that another checkout of the same project uploaded earlier); files over 5 MiB are never indexed (`index` and `setup` say how many were left out and name the first few; `.contextignore` is not needed for them); use `delete(action="project.purge", project_id=...)` to de-index server-side content (it cannot be undone, so it runs only through the `delete` tool, after the person confirms) |
| Project creation | when setup, `contextstream-mcp on` or indexing makes a project for a folder that no project holds | The project's name, its workspace, the folder's absolute path (which can include your username), and the repository's credential-free address when the folder has one. A project made with neither a path nor a repository would be a workspace hosted on ContextStream rather than the folder's | Link the folder to a project you choose instead: setup's picker, or `contextstream-mcp on --project-id <UUID>`. In a terminal, `on` asks before it creates a project; `--yes` creates one without asking |
| Checkout snapshot | Sent when a local hosted check opens a stream, including automatic preparation and opted-in speculative runs | Tree IDs, changed or deleted paths, changed file contents and the local checkout root. The worker can ask for the base tree's listing and files. The checkout of a `check` or `verify` call is the one around the folder the call names, also when the session started in another; none is sent of a folder where ContextStream is off. See [Checkout snapshots](#checkout-snapshots) | `CONTEXTSTREAM_CHECKOUT_SNAPSHOT=off`, `"checkout_snapshot": false` in `.contextstream/config.json`, or a prefix allowlist in `CONTEXTSTREAM_CHECKOUT_SNAPSHOT_REPOS` |
| Tools the API defines for your account | Available according to the account's settings. `check` runs when called or when an enabled hook schedules work | Tool arguments and workspace scope. A streamed tool can also send the checkout and the environment described below. See [Tool calls and environment](#tool-calls-and-environment) | `CONTEXTSTREAM_HOSTED_TOOLS=off` or turn off remote checks for your account. `CONTEXTSTREAM_HOSTED_ENV=off` omits the environment description and version probes |
| Command routing (Claude Code) | With the managed hook and a tool whose command hints match | The hook passes the command to `contextstream-mcp run`, which sends it with the normal hosted-check payload when a tool takes it. A local queue wrapper named in `CONTEXTSTREAM_QUEUE_WRAPPERS` is left out of the command sent. See [Tool calls and environment](#tool-calls-and-environment) | `CONTEXTSTREAM_HOSTED_TOOLS=off` or `CONTEXTSTREAM_HOOK_ENABLED=false` |
| Preparation (`:prepare`) | Background call from supported local hooks when `check` is available | Repository identity, workspace scope when known, detected language IDs and the normal snapshot stream | `CONTEXTSTREAM_HOSTED_TOOLS=off` or disable checkout snapshots |
| Speculative checks | Off until opted in | Changed paths for planning and the normal snapshot stream for each admitted check | `CONTEXTSTREAM_SPECULATIVE_CHECKS=off` overrides the account setting. The hosted-tool and snapshot switches also apply |
| Contract checks | On for eligible hosted MCP checks | Changed path names and bounded, filtered file contents for consumer checks | `CONTEXTSTREAM_CONTRACT_CHECK=off` skips the consumer check. The primary check keeps its normal payload |
| Verification gates | Off until set in workspace or project policy | Scope for the policy lookup. An enabled gate also sends the gate name, target tree ID and repository key when known | `GET` and `PUT /api/v1/mcp/hosted-tools/gate-policy`. `CONTEXTSTREAM_HOSTED_TOOLS=off` disables the local receipt lookups |
| Verification maps | Read when the project is planned or the map is opened | Planning sends paths and scope. Saving a map sends its directory rules and revision | Edit the project's Verification Map in Capsules or through the API |
| Editor lifecycle hooks | selected supported editors | Hook-specific MCP requests documented by generated rules | `CONTEXTSTREAM_HOOK_ENABLED=false` or uninstall/update the managed hooks |
| Agent check-in | on | With `init` and `context`, the MCP server tells the API that your agent is at work: its session id, the workspace and project, the last name of the working folder, the client's name, which machine and agent it is (see [Which machine and agent](#which-machine-and-agent-coordination)), and the first 120 characters of your message, marked as what the agent was asked. Those words are for you alone: the title of the session's own card in the Agent Hub is made from them, and teammates are never shown them. An `init` that a client makes by itself, before the agent's first call, checks nobody in. Where transcripts are off, or the conversation is not to be saved, the request says so. The API then keeps neither those words nor a title made from them, so your sessions do not hear by them that they work on the same thing. A client can say with a tool call which of its own sessions the call is from (Codex does): then `init`, `context`, this check-in and the request for coordination notices also name the session by that id, the one the hooks send, and for a subagent its own id and its session's | What teammates see of your agents: your coordination preferences in the app. The title: `contextstream-mcp configure --transcripts off` |
| Mid-run coordination notices | on where hooks are installed | While a session makes tool calls, at most every 35 s a detached background request asks for new coordination notices: session id, workspace/project scope, folder path, agent handle (`CONTEXTSTREAM_AGENT_NAME`, an `agent-<name>` scratch-folder name or, in a scratch or temporary folder only, the one word a `# name:` heading of its brief gives), the name of the tool the session is about to use (its name only, such as `Bash` or `mcp__github__create_pull_request`, never its input; at most 120 bytes), the name of the branch checked out in the session's working folder (read from the checkout's `HEAD` file; none for a detached HEAD or where Git capture is off), and on the first request a 500-character task summary. The same request is made once more when `init` gives the session an id, or `context` works under one the API was not told of, so that it knows at once that this id and the editor's own are one session. Where transcripts are off, or the conversation is not to be saved, a request that carries the task summary says so, and the API keeps neither the summary nor a title made from it; your sessions then do not hear by it that they work on the same thing. From 1.0.198 it also says which machine and agent it comes from (see [Which machine and agent](#which-machine-and-agent-coordination)), as do the requests of the session start and of the prompt hook (`user_prompt_submit`), which carries the same branch name; one request tells the API that the session is idle when a turn ends, and offline when the session ends; the ids of the notices a session was shown are marked delivered (not those a subagent of it was shown a copy of); and while the sync bridge runs, it makes the request every 45 s for the sessions of this machine whose hooks ran in the last 15 minutes, and says that it asks on their behalf, so that a closed session is not shown as active. Workspace members who can read the project see the session's branch and tool in the Agent Hub. Without hooks, the local MCP server makes the same request and adds notices to the next ContextStream tool result | `CONTEXTSTREAM_MID_RUN_NOTICES=0` (the session start's and the prompt hook's own requests are still made); interval `CONTEXTSTREAM_NOTICE_POLL_SECS` (5–300). The branch name: `CONTEXTSTREAM_GIT_CAPTURE=off` or `git_capture.enabled=false` (see Local Git capture) |
| Stops and wakes from the Agent Hub | on where Claude Code's or Codex's hooks are installed | See [Stops and wakes from the Agent Hub](#stops-and-wakes-from-the-agent-hub): with the prompt hook's request and the mid-run request above, what this client's hooks can do with a stop and how long ago you last typed to the session (a time, never what you typed); before a tool call is refused, the id of the stop with the workspace and session ids; whether the session's agent has used ContextStream's tools; and in Claude Code one connection per session while a reply runs, on which its hook hears of what you write or press on the Agent Hub. Where you turned waking on in ContextStream, it stays open while the session rests. Also what a session of Claude Code shows you and waits for: a question with its choices, or the kind of a permission | `CONTEXTSTREAM_MID_RUN_NOTICES=0` (all of it), `CONTEXTSTREAM_WAKE_IDLE=false` (waking alone) |
| Live run progress | sent when your assistant calls the `progress` tool; where hooks are installed and you turned it on (`CONTEXTSTREAM_RUN_PROGRESS_AUTO=on`; off by default), also the signals in [Live run progress from the hooks](#live-run-progress-from-the-hooks) | The report as your assistant wrote it: a title, the step it is on, its checklist, a percentage, links it opened (PR, preview, deploy), what it waits on and a final summary; the workspace and project, and the ticket, loop, plan and step ids the report names; the id of the ContextStream session it comes from; a run key (on the local server, a random id made for the MCP process plus the ticket id; on the hosted gateway, a digest of the session or caller plus the ticket id; or the key your assistant gave); the agent: the name you configured (`CONTEXTSTREAM_AGENT_NAME` or an `agent-<name>` scratch-folder name), else the name the MCP client gives itself with four characters of the session part ("Claude Code 3fa9") and an id made of the client name and eight of them, so two sessions are two agents; never a folder, user or host name. Workspace members who can read the project see it live. After a report, the local MCP server sends a background request every 30 s with only the workspace, project, run key and agent (no session id, no step and none of your assistant's words), so the run is shown as live while the session is open; it stops when the run is reported finished, when the MCP process exits, or after four hours without a report. The hosted gateway sends no background request, except in the workspaces its operator lists in `CONTEXTSTREAM_RUN_PROGRESS_SIGNS_WORKSPACES` (none by default): there a tool call of a session it can tell apart (by the session header or `Mcp-Session-Id`, never by a name alone) counts as a sign of life for that session's own default run, the one its reports that name no run and no ticket go to. At most once a minute, under your own key or sign-in, the gateway reads that run and, when it is open, not waiting and reported on within four hours, sends a bare report with only the workspace, the run id and the run's agent. It does so only once the API has said whose that key or sign-in is: the gateway asks the API for the account (`GET /auth/me`, under your own key or sign-in) when you connect, and again after a report of yours was recorded under a key or sign-in it has no such answer for, at most once a minute. No other answer of the API counts, and a refusal ends it. The gateway remembers the answer as two digests (of the key or token, and of the account id), never the key, the token or the id: for ten minutes, or, for a key or sign-in a run was reported under, for as long as that run can get a sign (four hours). Signs are counted by that account: sixty a minute in a workspace, whatever keys and sessions it uses. Runs reported under your own `run_key` or on a ticket get no such sign | `CONTEXTSTREAM_RUN_PROGRESS=off` (the tool then answers that reporting is off and sends nothing) |
| What a person sends a run | asked for where the `progress` tool or the hooks know a run reported under a full API key or, on the hosted server, under the caller's own OAuth app token; answered where ContextStream delivers to the workspace (elsewhere the API answers 404, and is then left alone for ten minutes) | See [What a person sends a run](#what-a-person-sends-a-run): a read with the workspace id and the run id; for what waits, a claim with the run id and the agent's labels; where the claim's answer asks for it, that the words were returned to your assistant; and, when your assistant confirms it, the note it wrote and the claim's token | `CONTEXTSTREAM_RUN_PROGRESS=off` (no run is reported, so nothing is asked), `CONTEXTSTREAM_MID_RUN_NOTICES=0` (the hooks do not ask) |
| Usage metadata | on | A random installation ID stored in `~/.contextstream/installation.json` (never derived from a hostname, username, path or hardware), plus the client name and version, OS family and version, and CPU architecture, go in `X-ContextStream-*` headers on the server's API requests; `init` adds the editors setup configured. Two events posted to `/api/v1/activation/events` add workspace, project and session IDs: `first_mcp_action_succeeded` (once per session; tool name and operation category) and `mcp_connection_failed` (stage, error code, HTTP status). The metadata carries no file contents, queries, tool arguments or paths | `CONTEXTSTREAM_ACTIVATION_EVENTS=off` turns off the headers, the `init` fields, the events and the hook rule reports below; the original `CONTEXTSTREAM_ACTIVATION_SCHEMA_VERSION=0` still works |
| Hook rule reports | on where hooks are installed | When the hook that runs before a tool call applies one of ContextStream's rules (for example: `init` comes first, search before a broad local search, plans and docs are saved in ContextStream), it posts a report to `/api/v1/analytics/compliance/events`: the rule and its class, whether it was kept, how it was checked and its severity, the client's version, the editor, its model where known, the workspace and project IDs, the editor's session ID, and the tool's name with a fixed word for the reason or kind. For ContextStream's own tools it can also name the action that was called, such as `capture_plan`. Three values are the same in every report: `is_enforceable` (`true`), `runtime_id` (`contextstream-mcp`) and `evidence_source` (`managed_hook`). It carries no message, no other tool arguments, no file contents and no paths. The compliance figures in your account are made from these reports | `CONTEXTSTREAM_ACTIVATION_EVENTS=off`, set where your editor starts, so that its hooks see it (the `env` of an MCP server entry reaches only the server); `CONTEXTSTREAM_HOOK_ENABLED=false` turns off the hooks and with them the reports. The rules work the same without the reports |
| Session header (Claude Code, hosted server) | on where setup wrote Claude Code's hosted entry | Headers that `contextstream-mcp hook mcp-headers` prints when Claude Code connects (its `headersHelper`), sent on every request of that session whatever the workspace. `X-ContextStream-Client-Session` holds a random id, never derived from a hostname, username, path, key or the editor's session id. From 1.0.198 `X-ContextStream-Device-Id`, `X-ContextStream-Device-Name` and `X-ContextStream-Device-Os` say which machine it is (a random ID, the name you gave it or a neutral one, and its operating system; never the hostname), and `X-ContextStream-Agent-Name` and `X-ContextStream-Agent-Title` name your agent where you named it. See [The session header](#the-session-header-claude-code) | `CONTEXTSTREAM_RUN_PROGRESS=off` (the command then prints none of these headers) |
| Local Git capture | on | Event type; commit SHA/time; branch/ref names; aggregate additions, deletions and files changed; first-line commit subject bounded to 256 characters and redacted; opaque `checkout-v1:<uuid>`; canonical credential-free repository remote; optional session/agent label | `CONTEXTSTREAM_GIT_CAPTURE=off`, or set `.contextstream/config.json` `git_capture.enabled=false`; restrict `git_capture.events`. Either also keeps the branch name out of the prompt hook's and the mid-run poll's requests |
| On or off by folder | `everywhere` on a machine set up before (unless the account chose); the first setup on a machine asks, offering the account's choice, else `projects` | In a folder where ContextStream is off, nothing from the hooks, the sync bridge, Git capture, the local server or the relay. Claude Code's connect command and the relay send `x-contextstream-active` (`on` or `off`, never a path). The account's choice (`GET /api/v1/users/me/active`) and, under `projects`, the project listing are read with no folder. See [Folders where ContextStream is off](#folders-where-contextstream-is-off) | `contextstream-mcp configure --active everywhere` or `projects`; `contextstream-mcp off` and `on`; `CONTEXTSTREAM_ACTIVE`; `"active": false` in a checkout's `.contextstream/config.json`; `contextstream-mcp configure --offers off`. `CONTEXTSTREAM_ACTIVE_ACCOUNT_REFRESH=off` stops the two reads |
| Session journal | Off | The journal stays local. The optional upload below sends only selected fields | `CONTEXTSTREAM_SESSION_JOURNAL=on` turns it on. What a session's folder holds is removed once nothing was written to it for 7 days, and the session's counts 180 days later ([Local state](#local-state) says when). Delete `~/.contextstream/journal` to clear it at once |
| Journal upload | Off | The session ID, the repository key, and the workspace and project IDs when known. For each tool call: its time, turn and place in the session, an ID made from that place and time, how many edits and compactions came before it, its kind, command class, success, exit status, duration and a hash of the command. Only where the hook rules take it, also what a line of several commands ran: for each command that has a class (at most eight), its class, its success where the line's exit status says so, and a hash of the command with the folder it was run in. The line is read on this machine. A command that the editor keeps running in the background, or that ends in `&`, is sent without the success, the status and the duration, unless the editor says that it failed: its call returned before it ended. So is one that was interrupted, or that a failed `cd` kept from running. Where the hook rules take what a line ran, a script of your own that prints the name of a check beside a good end (`rustfmt 0`, `12 passed`) is sent with the class of that check and without its success; where they take it, an edit of a Markdown, reStructuredText or AsciiDoc file is sent with the class `docs`. The output and the path are looked at on this machine. Only where the hook rules ask for them, also the IDs of the runs the session reported (see [Runs beside the session](#runs-beside-the-session)). Only where the hook rules take it, also which conversation it is from and whether that is not saved; an upload of one that is not saved then holds no tool call (see [The conversation of the journal's calls](#the-conversation-of-the-journals-calls)). Sent at a turn's end or once 20 entries wait; where the hook rules say how many seconds an entry may wait (at least 5), at that pace while the session makes tool calls, and then an upload that the server did not take is tried up to six times in a row. Never a path, a command or output | Only when workspace hook rules are on and name an upload endpoint |
| Workspace hook rules | Off | The session ID, the repository key, and the workspace and project IDs when known, to fetch the rules for this session | `CONTEXTSTREAM_HOOK_RULES=on`. The rules are kept in the session's journal folder and are removed once nothing was written to it for 7 days |
| Hosted hook call at stop | Off | The session ID, the repository key, the workspace and project IDs when known, the turn number, whether an earlier answer kept the turn going, the agent's final reply for the turn, the turn's journal entries without paths or commands, and the checkout's tree ID. Only where the hook rules ask for them, also the IDs of the runs the session reported (see [Runs beside the session](#runs-beside-the-session)). Only where the hook rules take it, also which conversation it is from and whether that is not saved (see [The conversation of the journal's calls](#the-conversation-of-the-journals-calls)) | Only when workspace hook rules are on and name a stop endpoint |

## Saving one conversation or not

Tell your agent that you do not want a conversation saved, or that you do. It passes that on once, as `save_exchange`
on a `context` call with the conversation's `session_id`. The answer says what became of it, in a line that begins
with `[SAVING]`.

- **Where it is kept:** the API keeps it with your account and the conversation's session ids: whether to save it, and
  since when it was not saved. No text is kept with it. It holds after a restart and in your other clients, and the
  hooks go by it. What you say later replaces it. It is deleted with your account, not with the transcript.
- **What "do not save" covers:** from then on nothing that you or your agent say in the conversation goes into a
  transcript or into a hook's event, and the hooks send no copy of the conversation before a compaction or at its end.
  When a tool call or a turn fails, the event says the kind of error, not its text, which can quote what a command
  printed. The API writes no notes of the conversation, keeps no title made from it, and takes your words off the
  session's live entry. Your sessions hear by that entry when two of them work on the same thing, so they do not hear
  it of this one. Messages that agents send each other arrive as before. The journal upload, which is off as shipped,
  holds no tool call of the conversation from then on where the hook rules take that word
  ([The conversation of the journal's calls](#the-conversation-of-the-journals-calls)).
- **What it does not cover:** what was saved before stays until you delete it. Where hooks save your messages, that
  includes the one you say it with, because they run before your agent reads it. Your messages are still sent to find
  what fits them, as described above. Tasks, plans you approved and documents are records of their own and are kept as
  before.
- **Taking it back:** "save it" holds from then on. What was said in between stays out.
- **Another session id:** after a compaction the conversation can get a new one. Your word goes with it where hooks are
  installed, in Codex, which names its own session with each call, and on a local server that goes on running.
  Elsewhere, say it again.
- **Several chats in one editor:** one local server can serve them all. "Save it" counts for the conversation it was
  said of. "Do not save it" also counts for a call that names no conversation, and for one that begins without an id.
  The answer then says so.
- **Where the hooks do not hear it:** Factory Droid, Qwen Code, Gemini CLI, Copilot CLI and Kimi Code have no hook that
  sees your agent's calls. Their hooks save no transcript, but the first 500 characters of a message still go out as
  the session's task summary, which only you can see. In Claude Code the hooks hear it from the server that setup
  installed, not from the claude.ai connector. `contextstream-mcp configure --transcripts off` holds in all of these.
- **Local state:** the hooks keep your word in `~/.contextstream/save-choices.json`: for up to 512 conversations a
  digest of the editor's session id, whether to save it, whether the API has it, whether a part of the conversation was
  not saved, and when you said it. It holds no text and no id. It has no end by age, since a conversation can be taken
  up again weeks later. If you delete the file, the hooks hear it again from the API with your next message.

## Remote checks and verification

### Checkout snapshots

The initial HTTP request identifies the repository by its checkout folder name
and a SHA-256 digest of its `origin` URL. Without an origin, the input to the
digest is the sorted IDs of the repository's initial commits, or the resolved
checkout path before the first commit. The request sends the digest and folder
name. Someone who can guess the input can confirm it against the digest.
The repository key used for worker and gate requests combines a cleaned
folder name with a prefix of that digest.

If the API issues a stream, the stream sends the last commit's tree ID, the
snapshot tree ID, the absolute checkout root (which can include your username),
the repository-relative paths, Git modes and blob IDs of changed and added
files, and deleted path names. It sends a Git pack with the changed and added
blobs, including a changed symlink's target text. The worker can request the
base tree's full file listing and blobs from that tree or the changed set. The
client refuses other objects and builds the snapshot without changing your
Git index or object store. The hosted MCP gateway cannot take a snapshot of
your machine.

The change pack excludes Git-ignored untracked files and skips untracked
files in generated directories such as `node_modules`, a cache-tagged
Cargo `target` directory and `target/take-back/`, where `run --tests-here`
keeps the test executables it takes back. Tracked changes in those
directories can still be sent. The client skips changed files excluded by
`.contextstream/ignore` or a `.contextignore`.
For changed regular files, the client also checks credential filenames and
looks for private keys, service-account keys and AWS access key pairs in the
first 256 KiB of files up to 1 MiB. Those filters apply to the changed-file
pack. The worker can still request a withheld path's committed version from
the base tree, and deleted path names are sent separately. Withheld-file
reasons stay local on the streamed `check` path. A tool that takes an HTTP
snapshot attachment receives the repository identity, both tree IDs, change
counts and withheld path names and reasons.

A snapshot is of one repository. When files of another one lie in the
checkout, in a submodule or in a clone that Git does not ignore, no snapshot
is taken. The check runs on your machine, and you read which folder it was.
Worktrees of the same repository, a submodule that is not checked out and
whatever Git ignores do not count. The stream says that the checkout was
looked through for this. Nor is a snapshot taken when a changed file has a
name that is not UTF-8.

`CONTEXTSTREAM_CHECKOUT_SNAPSHOT=off` stops snapshots. You can also commit
`"checkout_snapshot": false` in `.contextstream/config.json`, or restrict
eligible repositories with `CONTEXTSTREAM_CHECKOUT_SNAPSHOT_REPOS`.
Gate lookups can still send the tree ID calculated locally.

### Tool calls and environment

The hosted server lists and calls tools the ContextStream API defines
when the API runs them without a stream or an attachment. It keeps the list
per credential for up to five minutes. Each call sends the arguments unchanged
with the request's credential. The API decides each call.

The hosted server asks for the list without a workspace ID. A local server
includes the workspace ID when known. On either connection, the initial call
sends the tool arguments, workspace scope when known, and the repository
identity for a streamed check. The folder a check names is sent as its path
within the repository. The workspace is the one that folder is linked to, else
the session's. The stream uses a token for that call. Your API
key authenticates the HTTP request. The client opens the API's WebSocket
address without following redirects. The stream also carries the run details
from the API, including the command, repository key, working directory
within the repository and time limits.

For `check`, `run`, `:prepare` and speculative checks, the stream can include
values for environment variables the API requests. The client filters
credential-like names and values with URL logins and forwards up to 32 values
of up to 4 KiB each. If a variable the API marks as local-only is set, the client
declines to open the stream after the initial request. The variable's value
stays local. By default the stream also includes the OS and CPU architecture,
CPU count, whether the process runs as root, how many files a command may hold
open when that is more than 1,024, the time zone and up to 32 tool versions.
`CONTEXTSTREAM_HOSTED_ENV=off` removes that description and skips the probes.
Forwarding requested environment variables uses its own filter.

When a remote run that passed printed that a variable is not set, `run` looks
for that name in its own environment and in the `.env` files of the command's
folder and the folders above it in the repository. If the name is there, the
command runs again on this machine, where a test skipped remotely may run.
Nothing of that look is sent or printed.

The standard request can ask for `NODE_OPTIONS`, `NODE_ENV`, `TZ`, `LANG`,
`LC_ALL`, `LC_COLLATE`, `LC_MESSAGES`, `LC_NUMERIC`, `LC_TIME`, `LC_MONETARY`,
`CI`, `FORCE_COLOR`, `NO_COLOR`, `TERM`, `COLUMNS`, `RUST_BACKTRACE`,
`RUSTFLAGS`, `CARGO_TERM_COLOR` and `CARGO_INCREMENTAL`. Some engines request
additional names. These values come from the process environment when set.
The environment description also derives the time zone from `TZ` or the
system's zoneinfo link when available.

For an explicit `check` or `run`, the stream's first message also carries a
run key: `r-` and 32 hex digits, 128 random bits made for that one run. It
names nothing. It is not derived from your account, machine, repository,
command or files, and the client does not store it. The hosted service uses
it to keep the run going for up to a minute if the stream breaks before the
result. The client then makes the call again: the same tool arguments and
repository identity go to the API for a new call token, and the new stream
sends the same key, the number of bytes of the run's output frames the client
already holds, and the same snapshot data as the first stream. If the service
still has the run, it sends the rest of the output and the result. Background
`:prepare` and speculative checks send no run key.

The client probes a tool found on `PATH` outside the repository, running it
directly for up to two seconds with install-suppression settings. For an explicit
`check` or `run` it does so in a folder of its own under
`~/.contextstream/versions`. That folder holds the plain versions that files such
as `.nvmrc`, `.tool-versions`, `mise.toml` and `package.json` name from the
command's folder up, and nothing else of the project, so a version manager answers
for the project and starts nothing the project names. It stays on your machine and
is used again for the same versions. When no file names a version, and for
`:prepare`, which a hook sends by itself, the client runs the tool in your home
folder. It runs rustup in the command's folder unless a `rust-toolchain` file from
there up names more than a toolchain. It uses `go version` for Go, `zig version`
for Zig and tries `java --version` followed by `java -version` for Java. Most tools
use `--version`. The client looks past banner lines and selects the version line
that starts with `Elixir` for Elixir. It removes path-like words, with
exceptions for Go's trailing OS/architecture and Elixir's `Erlang/OTP` label,
redacts user, home folder and host names of at least three characters, and
keeps up to 200 characters per version line. A version manager that has no
install-suppression setting may still try to install a missing version within the
time limit.

In Claude Code, the managed hook can route a matching shell command through
`contextstream-mcp run`. It uses command hints cached locally by credential
digest and API address for up to 12 hours and leaves shell permissions to the
client. The hook shows the rewritten command. The runner prints remote
output as it arrives and returns the command's exit status. If the remote
check declines or is unavailable, `run` runs the command locally with Bash
on macOS and Linux or `cmd` on Windows; with `--remote-only` it runs nothing
locally and exits with status 78. If you stop `run` (Ctrl-C, or a
caller's timeout that sends a hang-up or termination signal) while the
command runs remotely, it closes the stream with a normal WebSocket close
first, which tells the service to stop the run at once.

With `contextstream-mcp run --tests-here`, the stream also carries what to
take back: the kind (`cargo-test-executables`), this machine's target
(`x86_64-unknown-linux-gnu` or `aarch64-unknown-linux-gnu`) and glibc
version, and the file names and SHA-256 digests of up to 64 test executables
already in the checkout's `target/take-back/` folder. The service sends the
compiled test executables back on the same stream, and they run on this
machine. Where their tests expect the checkout at the path it had on the
runner, they run in a user and mount namespace of their own that shows the
checkout at that path; nothing is mounted for any other process.

Each executable's SHA-256 digest arrives on the same stream as its bytes.
The client checks it, and the size the service gave, before it keeps or runs
the file. That shows the transfer is whole and the file is the one the
service announced; it says nothing about whether the service itself can be
trusted. The client decompresses each stream in a separate process that
reads the stream and writes the file's bytes and touches nothing else. It
keeps the executables in `target/take-back/`, a folder it creates for your user
alone (mode 0700) and won't use if it's a symlink, another user's, or writable
by its group or by others. They stay until a later run brings others: it removes
those that no run used for a week, those that aren't among the 64 used last, and
the oldest when the folder holds more than 2 GB. A file there, `.built-at`, holds
the path the checkout had on the runner, so that the next run can tell without
asking the runner whether the tests could run here. It is not sent.

For a supported failing check with structured failure details, the client
can send a follow-up to `/api/v1/mcp/hosted-tools/calls/<call_id>/diagnose`
with those details, the base comparison if available, the time budget and
any known workspace, project and repository key. The text report can cite
matching context. The hosted service can turn repeated failures or a failure
followed by a passing check into a workspace lesson, using scrubbed check
metadata already received by the service.

### Preparation and speculative checks

A supported session-start hook, post-edit hook or prompt hook can start
`:prepare` in the background when remote checks are available. The prompt hook
starts it for a person's message only, and only when the hosted runner ran one
of the checkout's commands in the last 7 days, nothing has used the checkout's
remote machine for 10 minutes, and a hosted run came after the last wake a
message started. It reads that from the hosted-run times in
`~/.contextstream/check-times.json` and two stamps per checkout under
`~/.contextstream/prewarm/` (the stamps are empty files readable by you alone,
named by a digest of the checkout's path and cleared after 7 days; when the
trigger writes one, it makes the folder readable by you alone). None of it
leaves the machine. The hook reads them on a thread it does not wait for,
which starts with its context request and can run past the answer, so its
answer is never later for the wake; reads that have not finished when the hook
ends leave that message without a wake. On a file system that holds a read or write in
the kernel, such as some FUSE mounts, the hook's process, though not its
answer, can stay until it returns.

A check that can run on a session grant keeps files in
`~/.contextstream/session-grants/` (on Windows, `.contextstream\session-grants`
in your user profile). They are named by a digest and cleared an hour after
they were last written. `CONTEXTSTREAM_SESSION_GRANT=off` keeps none of them.
There are two kinds.

A grant file, one for each caller, workspace and repository, holds one of
three things:

- A grant: the signed token the API issued for your account, workspace and
  repository (valid for a few minutes), the time it ends, and the address of
  the hosted runner's session it is for. The token is sent to that address,
  in the `Authorization` header, each time a session is opened there, and
  nowhere else. The address must be at the service the API named for the
  call's own stream. The end time is read on this machine and not sent.
- A note that the API has no grant for you, kept 10 minutes: a time and
  nothing else. It is never sent.
- A note that the API had none for now (no credit, too many calls, or a
  failure), kept 1 minute: a time and nothing else. It is never sent.

A request file, one for each call the API has described (by caller,
workspace, arguments and checkout), holds what the API made of that call,
the time it did, and the address of the call's stream. It is kept 15
minutes. Part of it is sent to the hosted runner, and only when the same
check next goes on a session: the call's hello is then made from this file,
as the hello of a check with a token is made from the API's answer.

- Sent as kept: the command, its folder inside the repository, the
  repository's key, the two time limits, the `pipefail` setting and, when
  the call named any, its languages. They go with a new call id and with
  what every hosted check sends of the checkout and the environment (see
  [Tool calls and environment](#tool-calls-and-environment)).
- Kept, used on this machine and not sent: the names of the variables whose
  values a check forwards, the names of the variables that keep a check on
  this machine when they are set, and the names of the tools whose versions
  are described to the runner. The variables' values are never in the file:
  they are read from your environment when the check is made, and sent as
  for any hosted check.
- Kept and not sent: the call id the API gave, anything else in the API's
  description, the time, and the stream's address (a grant is used only at
  that service).

One thing from these files goes to the API: the repository's key, which the
API made, names the workspace when a grant is asked for. A check that runs
as before, with a token, sends the runner nothing from them.

On Linux and macOS the folder is used only if it is yours and yours alone
(mode 0700): one that anybody else could reach is closed to them and emptied
before it is written to, and one that is a link or another user's is not
used. A file is read only if it is a plain file that is yours alone (mode
0600). On Windows none of that is done: the folder and its files have the
permissions your user profile gives them, the folder is not narrowed or
emptied, and neither the owner nor the permissions of the folder or of a
file are checked. On every system a file is read only if it is a plain file
of at most 64 KiB, a grant with more than 10 minutes left is not used, and a
grant is used only at the service the API named for the call's stream.

A wake from a message sends the same `:prepare` the other hooks send, so it
adds occasions for the upload described next: a snapshot of the checkout with
your current changes can be uploaded with your message after a break, where
before it was uploaded at a session's start, after an edit to a dependency
manifest, or with a check. The worker a message starts is given the message's
folder when it starts and prepares that checkout only. Messages cause at most
one such upload per hosted run of the checkout (two for a hosted run from
before the computer's clock was set back by more than 10 minutes), and none in
a checkout the hosted runner ran no command for in the last 7 days.
`CONTEXTSTREAM_HOSTED_TOOLS=off` (or `CONTEXTSTREAM_REMOTE_CHECKS=off`) and
`CONTEXTSTREAM_SESSION_INIT_ENABLED=false` turn the message's wake off.

The HTTP call sends the repository
identity, workspace ID when known, the `:prepare` command with the preparation
flag and a five-second worker wait, and language IDs inferred from local
marker filenames. If the API issues a stream, the client sends a checkout
snapshot with the current changes and the usual environment fields described
above. The worker can fetch missing base tree data over that stream,
materialize the checkout and prepare dependencies. Preparation costs no
credits and failures are silent.

Opted-in speculative checks start after the post-tool hook sees a successful
edit and the debounce period elapses. The snapshot is of the checkout at that
point, so it can include other uncommitted changes. When a workspace is
configured, the planner receives its ID, the project ID when configured, the
repository key, up to 128 repository-relative changed or deleted paths from
the snapshot, and targeted scope. The client sends no file contents to the
planner. A background check admitted to run sends the selected command,
working directory when applicable, speculative flag and credit limit, local
opt-in when used, a one-second worker wait, repository identity and workspace
scope. Each check then uses the normal snapshot and environment stream.
The local credit limits control execution. The planning request can still
happen when those limits have been reached.

### Contract checks

After a successful remote `check` from a local MCP session with recorded
changes and a workspace, the client can make a second request to
`POST /api/v1/mcp/hosted-tools/contract-check`. The request carries the workspace
ID, the project ID of the checkout when known, the checkout folder name and origin
digest, and up to 200 distinct repository-relative paths from the snapshot.
This list includes changed, added and deleted paths. The API can receive
those names even if their contents are ineligible.

For selected changed and added files, the request also carries the path,
Git mode, SHA-256 digest and full UTF-8 contents of the blob from that
snapshot, encoded as base64. The client sends at most 24 files, up to 64 KiB
each and 512 KiB of decoded file bytes in total. Selection covers OpenAPI
and Swagger documents, protobuf, GraphQL, Avro, SQL and TypeScript declaration
files, and paths under `contracts/`, `openapi/`, `swagger/`, `api/`, `routes/`,
`handlers/`, `schema/`, `schemas/`, `types/`, `sdk/` and `proto/`. When the
snapshot has at most 24 added or changed files, ordinary `.ts`, `.tsx`, `.rs`,
`.go` and `.py` files are also candidates.

The client supplies contents only for eligible regular UTF-8 files. It
skips symlinks, snapshot exclusions, oversized files and recognized secret
filenames such as `.env` variants other than standard templates, `id_rsa`,
`.npmrc`, `credentials.json` and key files. It scans the full text of eligible
blobs for private-key blocks, service-account JSON containing a private key,
and AWS access key pairs. A match withholds the entire blob. Other embedded
values can still be present in the bytes. The primary check's snapshot has
already been sent according to the ordinary snapshot rules.

ContextStream looks up consumers in the same workspace using project graph
links and matching indexed contract paths, and uses each consumer's GitHub
connection to resolve its default branch. The MCP can open up to four
consumer streams. Each stream sends the API's run details, the consumer's
tree ID, and the contract bytes the API mapped to that consumer's paths.
The client sends an empty Git pack and no local environment values or tool
versions. If the worker needs consumer base files, the client ends the stream
without supplying them. The worker applies the change to a temporary copy.
The client reports a consumer as unverified when the worker cannot show
it applied the overlay. An unverified consumer is reported separately from a
compiler failure. A consumer check that runs is billed as a normal check,
subject to the usual cache and billing rules. The secondary request is
skipped for automatic preparation, speculative checks and shell `run`.

### Receipts and gate checks

The hosted service can record a passing receipt from a verified, signed
usage report for a remote run that exited successfully. The receipt includes
the call, workspace and actor IDs, repository key, target tree ID, command
digest, command family when available, engine when available, exit code
and verification time. The service creates it from the hosted run. The
client makes no separate receipt upload. A receipt for the primary check
is about that run. Consumer contract outcomes come back separately after it.

The receipt lookup matches the workspace, tree and repository key when
provided. With no required check families it accepts any fresh passing
receipt for that tree, which can include a qualifying `:prepare` run. Set
required check families when the policy needs proof that particular checks ran.

Local gate lookups send the workspace and project IDs when known to
`GET /api/v1/mcp/hosted-tools/gate-policy`. The policy can be cached on disk
for 45 seconds. When it enables the gate, a second request to
`GET /api/v1/mcp/hosted-tools/receipts/check` adds the gate name, exact Git
tree ID and repository key when available. Git's `pre-push` hook uses the trees
of the refs Git is sending. The editor's pre-tool gate uses the checkout tree,
computed locally with the snapshot exclusions. The requests carry no file
contents, checkout path, shell command text or task text. A push can also send
its ordinary metadata when Git capture is enabled. The local hook lets the
action proceed if the policy or receipt lookup fails. The editor's gate also
does so in a checkout with another repository's files in it: such a checkout
is never sent, so it can have no receipt.

### Verification maps

For targeted `verify`, the planning request carries the workspace ID, any
resolved project ID and repository digest, the normalized repository-relative
changed paths and the scope. Those paths can come from the input, a local
snapshot or Git status and diff. The planning request carries path names even
when snapshot uploads are disabled. If the planner returns a trace ID, the
client sends it with subsequent hosted checks so ContextStream can tie their
outcomes to the plan. Each remote check still sends its regular check payload.

The service can store edited directory names, planned commands and working
directories in a project trace and link eligible hosted calls to it.
Suggestions come from your recent traced checks that found regressions.
Opening the map reads stored rules by workspace and project. Saving it sends
those IDs, the revision and the complete rule list of directory, command
and working directory to `PUT /api/v1/mcp/hosted-tools/verification-map/<project>`.
The web app transfers no local file contents when it saves a map. A project's
Live Capsule can show its verification rules.

### Capsule and handoff summaries

ContextStream builds verification summaries for capsules and handoffs from
stored receipts and check metadata. These can include tree and commit IDs,
command families, status, known base failure counts and timestamps. Reading
the summary causes no checkout upload. A handoff can compare a target tree
stored in its metadata.

Creating a Review Capsule from a local MCP session is a separate, explicit
upload. The client sends the repository name, commit range, review text and
selected Git diff hunks or excerpts after local secret filtering, with the
workspace and project scope. The review can carry receipt information from
the hosted service.

## Live run progress from the hooks

Off by default. You turn it on for yourself with `CONTEXTSTREAM_RUN_PROGRESS_AUTO=on` in the environment your editor
starts with. Until you do, the hooks write no state, start no process and send nothing, and live progress is only what
your assistant reports with the `progress` tool.

With it on, where ContextStream's hooks are installed, they keep a session's live runs honest without your assistant
having to remember. Each signal is one `POST /api/v1/run-progress/report` made with your own key, the route the `progress` tool
uses. Workspace members who can read the run's project see it live, on the ticket and wherever runs are shown.

| When | What is sent |
|---|---|
| A tool call of the session sets a ticket to `in_progress` (`entity(kind="ticket", ...)`), and `init` on a 1.0.77 or later server (local, or the hosted gateway) has said who the session is | A run starts: workspace and project, the ticket's id and its own title, status `working`, a run key (the server's session part plus the ticket id, the key the `progress` tool uses), the agent, and a group id (the session agent's id). No step, and nothing your assistant wrote |
| A tool call of the session's own work (not one of ContextStream's) starts or ends two minutes or more into a turn, `init` on a 1.0.77 or later server has said who the session is, and the session has had no run: your assistant reported none and took up no ticket | The session's own run starts: the workspace and project `init` resolved (else the ones the folder is linked to, and the folder's project where `init` resolved a workspace and no project in it; without a workspace, nothing), the title "Working in" followed by the project's name as the server gave it (at most 80 bytes; "Working" alone without one), status `working`, a run key (the server's session part plus `session`, the key a `progress` report that names no run uses), the agent, and a group id. No step, and nothing your assistant wrote. At most once per MCP connection. This and the row above are the two cases that report a session whose assistant never called `progress` |
| Your assistant reports with `progress` after that | A report that names no run lands on the session's own run, which is your assistant's from then on (its title stays: the API sets a run's title when the run starts). A report on a ticket or under a `run_key`, or a ticket taken up, is another run: the session's own run then ends with status `stopped` and the sentence "The session reported its work as another run." |
| A run is open and the session's process is alive | Every 30 s: workspace, project, run, agent and group id, nothing else. Every 10 minutes instead while the run waits on a person. The project is the run's own. For a run your assistant reported without one, the next of these signals (within seconds) offers the project `init` resolved for the session, else the one the folder is linked to, and only when that project is in the run's workspace: the API then shows the run in that project. If the API refuses it (a project your key may not write), it is not offered again and the run is kept alive as it was reported |
| Your assistant's turn ends | Status `waiting_input` with `waiting: {"on": "person"}`. No question text |
| You send a prompt, or the assistant calls a tool, after that | Status `working` |
| A tool call starts ten minutes or more after the last step your assistant reported, or at any time on the session's own run while your assistant has reported nothing on it | One of seven fixed sentences, picked by the tool's name alone and sent at most once a minute: "Reading files", "Searching the code", "Editing files", "Running a command", "Reading the web", "Working with a subagent", "Using a tool". Never a file name, a command, prompt text or an MCP server's name |
| The session ends, a subagent ends, the session's process is gone, the session sets the ticket to another status, or the MCP connection was replaced | Status `stopped` and one fixed sentence, such as "The session ended without a final report." The hooks never report `completed` and never write a summary of the work |

- **The agent** is the one the `progress` tool reports for the session (see the table above), so a run keeps one name.
  A subagent's own run is named after its session and the subagent's type ("Claude Code 3fa9 · Explore"), with an id
  that holds a digest of the subagent's id.
- **Never sent with these signals:** prompt text, tool inputs or outputs, file names or contents, commands, a folder,
  user or host name, or the editor's own session id. Two other requests, both off as shipped, can name a session's runs
  beside that id: see [Runs beside the session](#runs-beside-the-session).
- **Local state:** `~/.contextstream/run-progress/<digest of the editor's session id>.json` holds the session's open
  runs and the signals not sent yet. Files untouched for a week are removed.
- **The keep-alive process:** tool-call hooks never touch the network. While a session has an open run, one detached
  `contextstream-mcp hook run-progress-beat` process sends its signals: one small request every 30 s for each open run
  (every 10 minutes while it waits on a person). Each session has its own; two sessions never share one. It looks every
  2 s for the session's own process and leaves within 30 s of that process ending, after ending the session's runs. It
  also leaves when the session ends, a minute after the last run closed, when the API refuses, or when the API cannot
  be reached five times in a row.
- **Codex:** Codex runs a hook only after you approve it, and as shipped setup writes three hooks for it: one at a
  session's start and one with each message, which hand the session its ContextStream context, and the mid-run
  notices before a tool call. The first two are not part of live progress and what this section says is never sent
  does not describe them: they ask the API for what applies to the session (your lessons, preferences and decisions)
  with the workspace, project and session ids and the folder path, and the one that runs with a message also sends
  the first 500 characters of the message as the session's task summary, which is how sessions hear of each other's
  work (`CONTEXTSTREAM_COORDINATION_CHECKIN=false` in Codex's environment keeps the message out of that request).
  The same two hooks do the same in Claude Code and Cursor. Where `CONTEXTSTREAM_RUN_PROGRESS_AUTO=on` (or `CONTEXTSTREAM_RUN_PROGRESS_SIGNS=on`) is
  set in the environment `contextstream-mcp setup` or `update-hooks` runs in, setup also writes
  `contextstream-mcp hook run-progress` under `PostToolUse` and `Stop` in `~/.codex/hooks.json`. Approve both with
  `/hooks` in Codex CLI and reload the session: Codex skips an unapproved hook without a word, so setup says which
  ones wait on every update and `doctor` warns until Codex has them. That hook does live progress and nothing else:
  it reads the answers of `init`, `progress` and a ticket's status change, notes that a tool call or a turn ended,
  prints nothing and never touches the network. The mid-run notices hook notes that a tool call starts; its command
  is unchanged, so its approval stands. What is sent is the table above, with two differences: after a turn ended, a
  Codex run says `working` again with the next tool call (not with the prompt), and a Codex session's end is told
  from its process ending. With both switches off the next `update-hooks` takes the two hooks out, and `uninstall`
  always does; your own Codex hooks are never touched. Until you turn it on and approve them, a Codex session gets
  none of this section, as before.
- **Factory Droid, Qwen Code, Gemini CLI, Copilot CLI and Kimi Code:** setup writes each of them two hooks, one at a
  session's start and one with each message, which hand the session its ContextStream context. They are not part of
  live progress, and what this section says is never sent does not describe them: they make the same requests as
  Codex's two (your lessons, preferences and decisions, asked for with the workspace, project and session ids and the
  folder path; with a message, its first 500 characters as the session's task summary, which
  `CONTEXTSTREAM_COORDINATION_CHECKIN=false` in the client's environment keeps out). For these clients they keep no
  transcript of the session and report no live progress. Gemini CLI's session-start text waits in
  `~/.contextstream/held-hook-text/`, one file per session that only you can read, until the session's next message
  takes it with its own; a file no message took is removed after a week.
- **Windows:** the session's process cannot be watched there. A session that crashes is shown as stalled and later as
  lost, not as ended, and the keep-alive process leaves 10 minutes after the last hook event (60 minutes when a tool
  call never reported back).

Controls, per machine (set them in the environment your editor starts with):

- `CONTEXTSTREAM_RUN_PROGRESS_AUTO=on`: the hooks report as this section says. Unset or `off`, which is the default,
  they report nothing: no run starts by itself, and a run your assistant reports is not kept alive, shown as waiting
  between turns or ended by the hooks.
- `CONTEXTSTREAM_RUN_PROGRESS_SESSION_AFTER_SECS` (120 when unset; 0 to 3600): with the automatic reports on, how many
  seconds into a turn a session works with no run before the hooks start its own. The two minutes leave your assistant
  time to report first, under a title of its own. It changes nothing while the automatic reports are off.
- `CONTEXTSTREAM_RUN_PROGRESS_SIGNS=on` (off by default): with the automatic reports off, the hooks send only signs
  of life for the runs your assistant reported with `progress`, known by the run id its answer named: after a real
  hook event (a tool call starts or ends, a prompt arrives), at most once a minute per run, a request with only the
  workspace, the run id and the run's agent. Nothing for a run that waits, that its agent has not reported on for
  four hours, that a subagent reported last once that subagent stopped, or that a session reported under a session
  part that ended (the MCP connection was replaced); no run is started, set waiting, stepped or ended. The same
  switch sends the agent's name in the session header ([The session header](#the-session-header-claude-code)).
- `CONTEXTSTREAM_RUN_PROGRESS=off`: live progress is off altogether, whatever the switch above says. Nothing is sent,
  no state is written and no process is started, and the `progress` tool also answers that reporting is off.
- An API that answers 401, 403 or 404 to a report ends reporting for that session.
- There is no workspace-wide or per-person setting yet. It needs a change to the ContextStream API and is tracked
  there; until it exists, the two switches above are the controls.

## Runs beside the session

A live progress report never says which of your editor's sessions made it. With `CONTEXTSTREAM_HOOK_RULES=on`, two other
requests can. The journal upload and the hosted hook call at stop carry the editor's session id, and where the hook
rules answer lists `runs` under `takes`, both also carry the ids of the runs that session reported with `progress`: at
most eight, the ones it reported last, a finished one included.

- **What it tells:** which session a run came from, and so which of the session's journal entries belong to its work.
  They are ids only. The titles, steps and summaries of a run are in its own reports.
- **To whom:** the ContextStream API that gave the rules, under your own key, as the rest of those two requests.
  ContextStream shows these entries to you, not to other members of the workspace.
- **When:** with each of the two requests while the rules hold. A server that does not list `runs` is sent none, and
  its requests are what they were. The request that fetches the rules never names a run.
- **Only its own:** each session names the runs its own `progress` calls reported, never another session's.
- **Only where they were reported:** a run is named under the account and workspace of the folder the session worked in
  when it reported it, and under no other. A session that goes on in a folder of another account names none of its
  earlier runs there. One that the call, its answer or the session's `init` places in another workspace than the
  folder's is not named at all.
- **Local state:** where hook rules are on, the ids are kept in the session's folder under `~/.contextstream/journal`
  (`state.json`), with a digest of that account and workspace, and with or without the journal. They are removed once
  nothing was written to that folder for 7 days ([Local state](#local-state) says when).
- **Controls:** `CONTEXTSTREAM_HOOK_RULES` unset or `off`, which is the default, sends neither request and keeps no id.

## The conversation of the journal's calls

The journal upload and the hosted hook call at stop go by the editor's session id. Where the hook rules answer lists
`saving` under `takes`, both also say which conversation they are from, and that it is not saved when that is so.

- **Which conversation:** ContextStream's id for it (`session_id`), once a hook saw your agent's `init` or `context`
  call, and the session that started this one (`parent_session_id`), where the editor's hook names it. An id that the
  hooks do not know is left out. What a subagent does inside a session is the session's own.
- **That it is not saved:** `transcripts_off`, where you said not to save the conversation, and where transcripts are
  off for your messages or for the replies. The requests of a conversation that is saved do not have the field.
- **The upload** of a conversation that is not saved holds no tool call. It goes out once while that lasts, not with
  every step. What waited at that time is not uploaded later either, nor what waits when you have the conversation saved
  again; what is done from then on is.
- **The call at stop** holds the entries of its turn and the agent's final reply also then, because its answer goes by
  them. It says that the conversation is not saved, also when that was so for a part of the turn only.
- **To whom and when:** the ContextStream API that gave the rules, under your own key, with each of the two requests
  while the rules hold. A server that does not list `saving` is told none of this and gets both requests as before,
  whether or not the conversation is saved.
- **Local state:** the journal on this machine is kept as before, whether or not the conversation is saved. Its
  `state.json` also holds the number of the last entry that was left out.
- **Controls:** `CONTEXTSTREAM_HOOK_RULES` unset or `off`, which is the default, sends neither request.

## What a person sends a run

When your assistant asks a person something through ContextStream (a `progress` report that waits on a person, an
approval or a sign-in), the person can answer there, and can write to a running assistant. ContextStream keeps what
they sent as a delivery for the run, and this client fetches it under your own credential. The API offers this only to
workspaces it is switched on for; for every other workspace the paths answer 404, as a path that does not exist.

| When | What is sent |
|---|---|
| The `progress` tool recorded a nonterminal report under a credential that receives (see below), or read a run this session reported | One `GET /api/v1/decision-requests/deliveries` with the workspace id and the run id. On a 404, or a 503 `deliveries_not_ready`, the workspace is not asked again for ten minutes |
| Something waits for the run | `POST .../deliveries/<id>/claim` with the run id, the agent labels and a random attempt id as the claimant’s agent id. Only a response naming that attempt can be shown. The background read cannot claim. A report or an explicit get takes the claim inline and returns the words. The claim's answer carries a token the session keeps in memory |
| The answer that returns the words to your assistant is ready, and the claim's answer listed `inserted` under `reports` | One `POST .../deliveries/<id>/inserted` with the claim's token, the word `tool_result` and the run id. See [below](#that-the-words-were-returned) |
| Your assistant confirms it (`progress(action="reply", ...)`) | `POST .../deliveries/<id>/applied` with the note your assistant wrote, which the person reads with the run, and the claim's token |
| Your assistant declines it (`progress(action="decline", ...)`) | `POST .../deliveries/<id>/declined` with `moot` or `cannot_apply`, its note, and the claim's token |
| Hooks are installed, the session reported a run, and it makes tool calls | The mid-run poll (at most every 35 s, a detached request) makes the same read for each run the session reported, at most eight. It claims nothing; it tells your assistant in one line that something waits and how to read it |
| Your assistant started `contextstream-mcp await-answer` before it ended its turn | The same read every 20 s (every 2 minutes after a 404 or a 503 `deliveries_not_ready`, and after failures up to every 5 minutes) for at most four hours. It claims nothing: it ends with one notice that something waits, and your assistant reads it with `progress` |

- **What a delivery can do:** it is shown to your assistant as a person's words, with the sentence that it is to be
  acted on only within the task and the permissions the session already has. This client approves no tool call,
  changes no permission mode and trusts no secret or host because a delivery says so; the editor's own permission
  prompts decide as before.
- **One claimer:** only the session's own `progress` call claims, under the credential that reported the run, and
  it confirms with the claim's token. The token is kept in the server process's memory and is never shown to your
  assistant, written to a file or logged. When a token is lost, recovery requires a private local record of the credential, session,
  workspace, run, delivery and original claim attempt. Recovery first reads the run’s delivery list. A missing delivery or a newer claim is not reclaimed. When the list shows the same holder, recovery can request its token again; the current API omits active leases from this list. For a pending delivery with no intervening claim, recovery reuses the recorded attempt and omits the run id from the claim so it cannot rotate the token of an agent that took it after the read. The client checks the returned attempt and claim count before confirming. A replica without local evidence sends nothing.
- **Two credentials receive:** a person's full API key and, on the hosted server, the caller's own OAuth token of an
  app they connected (such as claude.ai, ChatGPT or Claude Code on the web). A local session that is signed in without
  a key, any other token that is not an API key, and a key limited to one workspace (`cbiq_ws_`) ask for nothing:
  ContextStream raises no request for a run reported under them and takes no message for it, because no answer can
  come back to them. The `progress` tool reads no delivery for such a session and never tells it to start
  `await-answer`.
- **The tool frames each delivery.** Every line of a person's words is quoted. When the API supplies a
  wrapped message, only its quoted body lines are used. The surrounding instructions and confirmation
  line always come from the local tool. When a report or a get of the session’s own run shows a delivery,
  the result text includes its complete `[PERSON ANSWER]` or `[PERSON MESSAGE]` block. In
  `structuredContent`, each `deliveries` entry carries its `id`, `kind` and the identical block in `frame`.
  The tool omits `deliveries` when it shows none.
- **Never sent:** the answer or message itself is not sent anywhere by this client. Nothing of the folder, the prompt
  or other tool calls goes with these requests.
- **Local state:** a session's hooks keep the ids of the runs it reported and of the deliveries it was pointed at in
  `~/.contextstream/mid-run-notices/<digest>.json`, removed a day after its last use. The `progress` tool remembers
  up to 512 tokens per delivery owner in memory for at most one hour. Its bounded local binding file stores ids, digests,
  timestamps and whether a claimed delivery was shown yet, never tokens or words (in the platform state directory under `contextstream/deliveries`, or
  `CONTEXTSTREAM_DELIVERY_STATE_DIR`). The HTTP gateway requires this directory to be set explicitly. Replicas can use a private shared directory supporting file locks and atomic rename. `await-answer` keeps an empty per-run lock file under `contextstream/waiters` in the user's state directory so only one local waiter polls; its lock is released on exit.
- **Gateway memory limits:** Each gateway process keeps at most 32 delivery owners per credential across its
  workspaces and sessions, and 256 owners in total. Only a claim in flight or an unshown delivery pins the
  owner's slot, an unshown delivery for at most five minutes after its claim returns; its age is checked on
  every admission, so no sweep is waited for. Claim tokens never pin: the private binding recovers them. One
  credential pins at most eight owners at a time; past that, its new owners and its owners about to claim are
  paused, and no other credential's slot is touched. At 32, a credential can replace only its own least
  recently used unpinned owner. At 256, a credential below its own limit can take a slot from the credential
  with the most slots among those with an unpinned owner. All slots count toward that total. The gateway
  evicts that credential's least recently used unpinned owner; if credentials tie, it compares their unpinned
  owners together. An owner with only reports is eligible for eviction immediately; its idle report evidence
  expires after 10 minutes. A later report still reads and claims inline for the session's own run: its
  default or ticket run, whose key the gateway derives from the caller and the session, or a run its
  ownership record on disk names.

  When a session is paused, the gateway still records progress. The report or `get` says
  “Deliveries are paused for this session; read again later.” The gateway logs one warning with an owner
  digest per refusal. If your session has never held a slot, report again to establish ownership.

  The wait is bounded. Each delivery request times out after five seconds and a claim is sent at most
  twice, so a claim in flight ends within about ten seconds, and its unshown delivery stops pinning five
  minutes later. With no new claims, every pin ends within about five minutes and ten seconds of the last
  claim. A credential's new claims extend only its own pause; another credential's session is paused only
  while at least 32 credentials each hold eight pins.

  An unshown delivery whose owner was evicted is neither lost nor shown twice. Its API claim stays, and the
  private binding marks it unshown; it stores no message text or token. When a read lists the claim again,
  the session claims it under the same attempt, and only the response that clears the mark shows it, also
  across replicas that share the binding directory. The current API omits active claims from its list, so
  the delivery comes back when the claim's lease lapses, within an hour, and is then shown once.
- **Controls:** `CONTEXTSTREAM_RUN_PROGRESS=off` (nothing is reported, so the tool asks for nothing),
  `CONTEXTSTREAM_MID_RUN_NOTICES=0` (the hooks do not ask). `await-answer` runs only when it is started.

### That the words were returned

A claim says only that your session holds a delivery. Where ContextStream asks for it, the tool also says when the
person's words were returned to your assistant, so that whoever wrote them can tell a message that was handed over from
one that is only held.

- **What it says:** that the words are in the result of a `progress` call. Not that your assistant read them, and not
  that it did anything about them: that is still for its reply to say. The words are not in the request.
- **To whom and when:** the same ContextStream API, under the credential that claimed the delivery, once for each time
  the words are returned. It goes out by itself after the tool's answer is ready. The answer does not wait for it, and
  if it is lost nothing sends it again.
- **Not for a pointer:** a notice that something waits returns no words, so nothing is sent for one. The hooks and
  `await-answer`, which only point, never send it.
- **Only where it is asked for:** each claim's answer says anew whether the API asks. Where it does not list
  `inserted`, nothing is sent for that delivery. Where it does and the API then answers with an error, such as a 404,
  it is not sent again for that delivery, and later ones are not affected.

## The session header (Claude Code)

Claude Code speaks the stateless form of MCP: it tells a hosted server nothing about which of your sessions a request
belongs to. Up to 1.0.77 every Claude Code session of one API key was therefore one agent in live progress, on every
machine. From 1.0.78 setup adds one line to Claude Code's hosted ContextStream entry (`~/.claude.json` and a project's
`.mcp.json`): `"headersHelper": "<path>/contextstream-mcp hook mcp-headers"`. Claude Code runs that command each time
it connects and adds the headers it prints to the entry's own.

- **The session:** `X-ContextStream-Client-Session`, holding 32 random hexadecimal characters. Nothing of the machine,
  the user, the folder, the key or the editor's own session id is in it.
- **The machine (from 1.0.198):** `X-ContextStream-Device-Id`, `X-ContextStream-Device-Name` and
  `X-ContextStream-Device-Os`, as [Which machine and agent](#which-machine-and-agent-coordination) says. The hostname
  is not sent.
- **The agent, where you named it:** `X-ContextStream-Agent-Name` with the agent name the session is given by the rule
  a local server uses (`CONTEXTSTREAM_AGENT_NAME`, else `AGENT_NAME`, else `<name>` when the working folder is called
  `agent-<name>`), and `X-ContextStream-Agent-Title` with its title (`CONTEXTSTREAM_AGENT_TITLE`, else that name). Up
  to 1.0.197 the name was sent only with `CONTEXTSTREAM_RUN_PROGRESS_SIGNS=on`. The hosted server uses them as the
  agent of the session's live progress reports (all your sessions that send one name report as that one agent) and in
  coordination; it takes the name in its canonical form (lowercase letters, digits, `.`, `_` and `-`, at most 64
  characters) and ignores a value that has none. It is not used to tell your sessions apart and gives no access.
  Without a name or a title, neither header is sent.
- **What the session's id is used for:** the hosted server digests it together with your key into the session part of a live
  progress report (the agent's id and name, "Claude Code 3fa9", and the default run key). It is never used without
  the key, so a value chosen under one key cannot name a session of another, and a value of any other shape is
  ignored. A client on the stateful form of MCP is named the same way by its `Mcp-Session-Id`, also digested
  together with the key. When you are signed in instead of using a key, a digest of the account your access token
  names takes the key's place (of the whole token, when it names none), so two people who send the same value are
  two sessions. The token, the account id and the key are never part of a report and are not kept. A folder a
  hosted session named (`agent-<name>`) names its agent only under a key: when you are signed in, the agent is
  named by the header above or by the session, never by the folder. Under the same digest the hosted server keeps in
  its memory which ContextStream session `init` or `context` was last called for on that connection, for twelve hours
  or until it restarts, so that a live progress report names the session it comes from.
- **Local state:** Claude Code names the session's own process to the command (`CLAUDE_CODE_MESSAGING_SOCKET`). The
  id made for that process is kept in `~/.contextstream/mcp-connections/`, one file of 32 characters per session
  process, removed a week after its last use, so a session that reconnects keeps its agent. Where the process is not
  named (Windows), nothing is kept and a reconnect shows as another agent.
- **If the command cannot run:** Claude Code connects with the entry's own headers, as before, and the session is
  named by its key as in 1.0.77. The command reads no network and ends itself after two seconds at the latest.
- **A project's `.mcp.json`:** Claude Code runs a helper from a project file only in a folder whose trust dialog you
  accepted. In a folder that was never trusted (a headless `claude -p` run in a fresh checkout) it does not run the
  command, says so in one line on standard error, and connects with the entry's own headers.
- **Controls:** with `CONTEXTSTREAM_RUN_PROGRESS=off` in the environment Claude Code starts with, the command prints
  none of these headers and keeps nothing. Setup and update leave a `headersHelper` of your own alone. An existing install gets
  the line with `contextstream-mcp update`; until then nothing changes for it.
- Other editors' entries are unchanged. Not run on Windows.

## Which machine and agent (coordination)

Coordination passes notes between your agents, on one machine or on several. So that a note reaches the right session
on the right machine, from 1.0.198 the hooks' coordination requests, the local server's and Claude Code's connect
headers say:

- **The machine's ID:** the random ID in `~/.contextstream/machine-id`, the one project indexing sends. It is made
  once and is not derived from anything on the machine.
- **The machine's name:** the one you give it in `CONTEXTSTREAM_DEVICE_NAME`. Without one, its system and the first four
  characters of that ID, such as `Linux 7680`. The hostname is not read for it and not sent.
- **The operating system:** `linux`, `macos` or `windows`.
- **The agent, where you named it:** its name (`CONTEXTSTREAM_AGENT_NAME`, `AGENT_NAME`, an `agent-<name>` working
  folder or, in a scratch or temporary folder, the heading of its brief), its title (`CONTEXTSTREAM_AGENT_TITLE`,
  spaces allowed, such as "Lead Architect"; else the name) and the role the title says, such as `architect`.
- **From the hooks also:** the client (`claude`, `codex`), its own session id, and the last name of the working folder,
  whose path these requests already carried.
- **From the local server also:** the client's own session id, as the hooks send it, where the client says it. Codex
  says it in each call. Claude Code gives it to the server in `CLAUDE_CODE_SESSION_ID`; which session it is in after a
  `/clear` or a `/resume` the server reads in `~/.contextstream/process-sessions/`, where the hooks write it. So the
  hooks and the server are one agent on the Agent Hub.

You see your own agents and machines. A teammate sees them only where the workspace has turned team coordination on and
you take part in it; your coordination preferences there also keep the machine's name to yourself.

## Stops and wakes from the Agent Hub

On the Agent Hub you can stop one of your agents and let it go on again. The hooks of Claude Code and Codex carry that
out on this machine.

- **How a stop gets here:** the prompt hook's request and the mid-run request say what this client's hooks can do with a
  stop (`carries`) and how long ago you last typed to the session (`typed_ago_ms`). The answer names what is open for
  the session: an id, what to do, a text for the agent and one for you. So a stop reaches a working agent within about
  35 s, and at its next tool call where the hook in the background (below) hears of it. A session whose prompt hook has
  not run yet is never stopped, because it could not tell that you typed.
- **What a stop does:** the session's next tool call is refused, with the text for the agent. In Claude Code an agent
  that was told and calls a tool all the same has its turn ended, and so has a subagent at its next call. Codex's hooks
  cannot end a turn: each call is refused. Before each refusal one request
  (`POST /api/v1/coordination/orders/<id>/done`, with the workspace id and the session's ids) asks whether the stop
  still holds. When there is no answer within 1.5 s, it does.
- **What ends it:** what you type to the session where it runs, at once and also without a connection; "Continue" on the
  Agent Hub; or twelve hours. A prompt that the client gives the session itself does not end it: a background task that
  is done, a message of another session, a prompt on a schedule. To know those on a schedule, the hooks keep a short
  digest of each on this machine. It is not sent.
- **What you write to an agent:** once a session's agent has used ContextStream's tools, the mid-run request says so
  (`reads_queue`). The answer then leaves out what people wrote to it, and which card they took off it, and says only
  that there is something to read. The agent reads that itself with the `coordination` tool (`action="queue"`), and the
  API marks it as read then, not before. For an agent that has not used the tools the answer holds the words.
- **The hook in the background (Claude Code 2.1.345 or newer in a terminal, not on Windows):** with each prompt one
  starts and holds a connection open while the session is there, for twelve hours at most after a prompt
  (`GET /api/v1/coordination/orders/stream`, with the workspace id, the session's ids and how long ago you last typed).
  When you write to the agent on the Agent Hub, or take a card off it that it has begun with, it is told between two
  steps that there is something to read, once for each. Where you turned on "Wake my idle agents" in ContextStream, the
  hook wakes a session that rests when you press "Continue" or write to it. Where you have not, it wakes nobody and
  waits for that alone, because the Agent Hub offers to turn it on where you write to such a session. With
  `CONTEXTSTREAM_WAKE_IDLE=false` it ends with each reply. A card that you take off a session that rests wakes nobody. An
  agent's message neither wakes a session nor comes in this way. In `claude -p`, a session in the background and one that an editor or the SDK opened, the hook ends
  without asking.
- **What Claude Code asks you (2.1.357 or newer, not on Windows):** while a question with choices, a plan to approve or a
  permission stands open, the Agent Hub shows that to you alone (`POST /api/v1/coordination/check-in`, with the workspace
  id, the session's ids and how long it has stood there; again every ten minutes, and once more when it is over). Like
  every check-in of a hook it names the client and, unless Git capture is off, the folder's branch. Of a
  question the request has the words and the choices, unless transcripts are off or the conversation is not to be saved.
  Of a plan it says that there is one. Of a permission it says the kind, such as "May it run a command?", and for a tool
  of an MCP server that server's name, never what the call was given. All but a question in a terminal is shown after 8
  seconds. When it is over, a process on this machine reads in the session's own log (`transcript_path`). Nothing of that
  log is sent.
- **When an error ends a reply (Claude Code):** the session's check-in says that it rests, and what holds it: its account
  is out of usage, it has to be signed in, or an error. Of the error's text only the time is read at which the account
  has usage again. That time is sent, the text is not. You alone see this on the Agent Hub.
- **Answering a question from the Agent Hub:** in a terminal, a hook that runs as long as the question stands holds one
  connection open (`GET /api/v1/coordination/orders/stream`), reads what you write to the agent meanwhile
  (`GET /api/v1/tracking/queue`), and gives it to Claude Code as your answer. A teammate's or an agent's message is never
  taken for one. Nothing you write there approves a call or a plan. The question can be answered in the terminal as
  before.
- **What is kept here:** in the session's file under `~/.contextstream/mid-run-notices/`: the stop that holds it, with
  its texts; when you last typed; those digests; and the ids of the messages it was told of or woken for. The file is
  removed once no hook of the session ran for a day.

## Folders where ContextStream is off

ContextStream is on in every folder (`everywhere`) or only in the person's projects (`projects`), and
`contextstream-mcp off` turns it off in one folder, or in every folder a pattern matches. The rules that decide, in
order, and the files they read are in [`testing/on-off-by-folder/README.md`](../testing/on-off-by-folder/README.md);
what off means in each client is the table in [clients.md](clients.md#where-contextstream-is-on). The rules read
local files only.

- **Not collected or sent from an off folder:** every hook answers before its handler reads, records or sends
  anything. No hook adds context to the session, no hook transcript is saved, and the mid-run poll, live run
  progress, preparation, speculative checks and compliance events send nothing. Managed Git hooks capture nothing.
  The sync bridge drops the folder. When the folder it was started in (else its client's one root) is off, the
  local server lists no tools and answers every call with one line, without a request to the API; so does the
  relay, which then opens no connection and reads no key. No project is created. A client whose session start
  ContextStream can count on still loads its global rules block there: the block opens with the line that tells
  the agent to follow none of it where no ContextStream hook has spoken (the Rules column in
  [clients.md](clients.md#where-contextstream-is-on)).
- **The first session in a folder** that is off only because it is linked to no project (under `projects`) uses
  local files only: a checkout whose repository is plainly one of the account's projects is linked from
  `known-projects.json`, and a folder that looks like a project is offered once. Nothing about the folder leaves the
  machine.
- **Where it is weaker:** a client that does not tell ContextStream its folder keeps the hosted tools listed and
  usable there. Off then stops what ContextStream does by itself, not a call the agent makes. Claude Desktop's local
  server refuses only a call that names an off folder (`folder_path`).
- **Sent because of the feature:**
  - Claude Code's connect command (`hook mcp-headers`) prints `x-contextstream-active: off` in an off folder, and no
    session header; in an on folder, `on` (`default` where it is on only because no setting was chosen) beside the
    session header. The relay sends the same header when the folder is on. Only that word is sent, never a path.
    For an off caller the hosted gateway lists no tools, answers a call with the one line, and leaves
    `instructions` out of the handshake, without a request to the API.
  - The folder the command decides for is found locally: its own working folder, unless that is Claude Code's
    config folder (where Claude Code runs the command of its user entry); else the working folder of the Claude
    Code process above it (Linux: `/proc/<pid>/cwd`; macOS: `proc_pidinfo`); else the folder the session's start
    recorded in `session-folders/`. When none of these finds it, the word is `default`, as for a connection that
    names no folder. On Windows only the first applies, so the user entry's connection says `default` in every
    folder: the hosted tools stay listed, and in an off folder the tool-call hook refuses each call.
  - The account's choice: `GET /api/v1/users/me/active` with the usual credentials and no folder, by `where`, `on`,
    `doctor`, `configure --active` and setup, and by the detached process a session start leaves in an on folder,
    at most once in six hours for the machine. One request with a 1.5 s deadline; a 404, a 401, a timeout or any
    other failure changes nothing and says nothing.
  - Under `projects` only, the account's projects, by the workspace and project listings other commands use (3 s
    deadline), at the same times.
  - `CONTEXTSTREAM_ACTIVE_ACCOUNT_REFRESH=off` (also `0`, `false`, `no`) stops both reads.
- **Off deletes nothing:** projects, saved records and indexed content stay, the folder stays linked, and other
  machines are not affected.

### Local files

In `~/.contextstream/`. Each file is the person's alone (mode 0600 on Unix; one left looser by an earlier version is
tightened when it is next written), each JSON file is written whole (a new file renamed into place), and none holds a
key or a token. Only `active.json` and `active-account.json` are part of the contract other programs read.

| File | What it holds | Written by |
|---|---|---|
| `active.json` | The machine's own setting (`active`) and its list of folders and patterns, each `on` or `off`, as full paths | `off`, `on`, `configure --active`, setup, and ContextCode's `csc context on` and `off`; nothing that runs by itself |
| `active-audit.json` | Each change to `active.json`: the time, the program, the command, its folder or pattern, and the whole file before and after; the last 500 | The same commands |
| `active-account.json` | The account's choice (`everywhere` or `projects`) and when it was read. Removed when the account has none, on signing out, and when another account's key is saved | The account read |
| `active-account-state.json` | When a session start last asked, and a line still to be told | The account read, session start |
| `active-offer-told` | The time a machine set up before was told, once, that it can switch to `projects` | Session start |
| `known-projects.json` | For each project of the account: its id and name, its workspace's id and name, its repository as a credential-free remote identity (host and namespace), the last name of the folder it was indexed from, and flags read by the ranking. No local path. `account` is `local:` and the first 16 hex characters of a SHA-256 digest of the credential it was read with, never the credential; a list of another account's projects is not used. Removed on signing out and when another account's key is saved | The projects read, under `projects` only |
| `first-sessions.json` | The folders offered once and the linked folders given project rules, each as the first 32 hex characters of the SHA-256 of the folder's path, never the path (at most 2000 each); `"offers": "off"` after `configure --offers off` | Session start, `configure --offers` |
| `quiet-sessions/` | One empty file for each session of another client than Claude Code whose folder was linked at its start, named by the first 32 hex characters of the SHA-256 of the client's session id; removed after seven days | Session start |
| `linking/` | A marker named like the digests above while a session start links a folder, kept up to 5 s | Session start |
| `session-folders/` | For each Claude Code process, the folder of its first session start (a startup or a resume), as a full path (`{"folder": …}`), for the connect command. Named by the first 32 hex characters of the SHA-256 of the process anchor (the messaging socket's path and file identity); one untouched for a week is removed when another is made. Not written on Windows, where Claude Code names no process | Session start, in on and off folders |
| `process-sessions/` | For each Claude Code process, the id of the session it is in (`{"session": …}`), so that its local server names the same session as its hooks. Named by the same digest; one untouched for a week is removed when another is made. Not written on Windows | Session start and prompts, in on folders |
| `connection-answers/` | For each Claude Code process that connected while its folder was off: the header's word (`off`, `on` or `default`), when, and the folder decided for, as a full path. Named by the same digest; removed when the process ends, and one untouched for a week is removed when another is made | `hook mcp-headers` |
| `connected-off/` | For each Claude Code session that started or resumed in an off folder: that folder as a full path, the name of its process's answer, Claude Code's process id, the advice told, and the answers it was given the start text for or called a tool under. Named by the first 32 hex characters of the SHA-256 of the session id; removed when the process ends, and one untouched for a week is removed when another is made | Session start, the hooks of an on folder, session end |
| `rules-turned-off.json` | Each rules file `off` changed in a folder: its path, and its text before and after (`null` when `off` removed it), by folder, so that `on` puts it back byte for byte; at most 200 folders, and files up to 1 MiB. A folder's entry is removed by `on`, and the file when it is empty | `off`, `on` |
| `rules-held-back.json` | The editors whose global rules block is held back under `projects` (editor ids only) | Setup, `configure --active`, `update-rules` |

`active-offer-told` holds only a time. A link made by `on` or at a session start is recorded in `link-audit.json`
(the time, who linked, the folder's path, and the project and workspace before and after), as other links are; it
is written 0600 too.

## VCS minimization boundary

The VCS request serializer rejects filesystem paths and only accepts a valid
opaque checkout ID in the legacy `repo_path` field. Configured Git remotes are
normalized to a canonical HTTPS identity with usernames, passwords, query
strings, fragments, and transport-specific user information removed. Commit
author name/email and full commit bodies are never serialized. Free-text
subjects are first-line only, control-character stripped, redacted for obvious
paths, emails, URLs, and secret assignments, and bounded to 256 characters.

These rules are enforced twice: when the validated checkout binding is converted
to an event and again immediately before the HTTP request is built.

## Local state

The client stores credentials and editor configuration on the user's machine.
The npm launcher stores only the exact-version binary and verification metadata
in the user cache. Cache files are not transcript or project content. The files
kept for on or off by folder are listed under
[Folders where ContextStream is off](#local-files).

- **Local state:** with `CONTEXTSTREAM_SESSION_JOURNAL=on`, the hooks keep a journal of each session's tool calls in
  `~/.contextstream/journal/<digest of the editor's session id>/`. `state.json` holds the session's counters (turns,
  compactions and edits), for each file read or edited when it was last read and the SHA-256 of its last edit, and for
  each failing command, by a digest, how many times it failed since it last succeeded. With workspace hook rules on it
  also holds the ids of the last eight runs the session reported, with a digest of the account and workspace they were
  reported under, and, once entries were left out because the conversation was not saved, the number of the last of
  them. `entries.jsonl` holds one line,
  with its time and the tool's name, for each file read (the file's path), edit (its path and SHA-256), shell command
  (the command, whether it succeeded, its exit status and how long the editor says it took; none of the three for a
  command that the editor keeps running in the background, that ends in `&`, that was interrupted, or that a failed
  `cd` kept from running), compaction and turn's
  end. Once it passes 2 MiB it is renamed `entries.1.jsonl`, replacing the one before. When both switches are on, `stop-results.jsonl` records
  the time, turn number, result (including skips, timeouts and whether a block was printed), time spent preparing
  the answer and elapsed time to printing. For calls it also separates checkout time, whether that read timed
  out, and time waiting for the response, and keeps the id the server gave the request, when its answer named a
  plain one. At 128 KiB the file rotates once to `stop-results.1.jsonl`. These
  files stay local. After a printed block, `state.json` remembers until the turn ends whether the checkout
  read timed out. In that case a retry gives a fresh read at most 50 ms and omits the tree ID if unavailable.
  A prompt can renew rules with an active Stop endpoint halfway through their lifetime. Tool hooks still read
  the local copy, and expired rules remain unusable. A workspace can also supply a command class for commands
  with a numeric result. The hook checks the first 16 KiB of standard output locally for a quantity.
  Workspace patterns match only the command.
  For a script of your own, fixed patterns of the hook look through the same 16 KiB for the name of a check.
  Only the class name is kept, never the number or output. The optional journal upload and the hosted hook call
  at stop send only what their rows under [Defaults](#defaults) list.
- **How long the journal is kept:** once nothing was written to a session's folder for 7 days, all it holds is removed,
  the hook rules fetched for the session (`rules.json`) included. This also holds where the journal is switched off
  now. Only the session's counts stay, for 180 days more, so that a session that goes on does not use a number twice.
  `state.json` then holds six numbers (the version of its format, the last entry, the last entry sent, turns,
  compactions and edits) and no command, path or name. The empty lock files stay beside it, and the folder is still
  named by the digest of the editor's session id. The folder of a session that counted nothing is removed whole.
- **When old journals are looked for:** at most once a day, when a session starts or you send a message in a folder
  where ContextStream is on. So they can stay for longer than 7 days. The look spares the session it starts with,
  however old its folder is. Another session that is still open but wrote nothing for 7 days loses its entries, and
  those that were not uploaded by then are not sent. In the same way, sessions that start together can still remove
  each other's old entries. Nothing is removed through a link, so where `~/.contextstream` itself is one, all of it
  stays. The file `swept` beside the folders holds the time of the last look. Other local files are not part of this.
- **Where they are never looked for:** where ContextStream's hooks do not run at a session's start or with a message.
  The hooks are not installed there, or are off (`CONTEXTSTREAM_HOOK_ENABLED=false`), or ContextStream is off in each
  folder you work in. Then, or to clear the journal at once, delete `~/.contextstream/journal`.

## Deletion and unbinding

- `delete(action="project.purge", project_id=...)` removes indexed project content
  while retaining the project record. It cannot be undone, so `project(action="purge")`
  refuses and points here: it runs only through the `delete` tool, after the person
  confirms.
- `project(action="forget_local")` removes the machine's local mapping without
  deleting server-side data.
- Remove managed MCP/rules/hook entries with the setup uninstall/cleanup flow.
- Remove the npm binary cache by deleting only the ContextStream MCP cache
  directory shown by your platform's cache conventions.

Hosted-service retention, account deletion, and subprocessors are governed by
the current ContextStream privacy documentation and account controls.

## Optional deep project learning

Your signed-in dashboard shows the current server consent text, with a checkbox
that starts unchecked. The CLI cannot grant consent and the MCP tools expose no
consent mutation. `configure` accepts `--account-learning [status|on|off]`
(alias `--deep-learning`), and `setup` accepts `--account-learning on|off`:
`status` (or bare `--account-learning`) shows your current state; `on` opens
Account → Privacy (`https://contextstream.io/dashboard/account/privacy`) in a
browser when available—or prints the URL on headless machines—unless consent is
already active for the current terms; `off` withdraws using your saved
credentials. Interactive `setup` offers the consent prompt once for first-time
users (and once per updated consent version when `requires_reconsent` is set),
storing a per-account dismissal locally in `~/.contextstream/account-learning.json`
when you say no so later setup and update runs stay quiet. Dry-run changes
neither the account nor browser state.

Collection stops immediately on withdrawal. Learned history and generated
learning items are queued for deletion in live systems within 30 days. Ordinary
content you saved remains. Learned data is never sold or used to train AI models.
Learning events and signals have a 180-day retention window; consent audit records
document your choice. A reconnect does not opt you in or reset your choice.
