# Changelog

## Unreleased

- **The `check` tool gives the real reason when there is no remote result.** It began most reasons with "the remote machine can't match this one", also when no machine was to blame, for instance because an account was low on credits. Now you read the service's own reason, and "the remote machine can't stand in for this one" only where the check needs your machine.
- **The `check` tool no longer says "was not run remotely" of a check that was ended early.** It says "has no remote result".
- **`run` now says plainly when the remote output you have seen doesn't count:** when the service ended the run, or the remote machine couldn't vouch for it. The reason follows. What `run` does next hasn't changed.
- **The line before a remote run's output no longer promises a run on your machine.** It said "if the host does not stand by it, it runs here", which is untrue when a program that the command needs isn't installed on your machine. It now says that a later line tells you if the output doesn't count.
- **A refusal that has nothing to do with your command or your project no longer keeps a check on your machine for a day.** Until now it could, for instance when the permission for that one call had just run out.
- **Compacting or ending a very long session no longer takes gigabytes of memory.** The hooks `pre-compact` and `session-end` read the whole session file into memory: a file of 5 GB took 9.6 GB. They now read it line by line and hold a limited part of it, whatever its size: a file of 300 MB takes about 60 MB. They send the newest messages up to the 2 MB that the API takes. A longer session was refused before, so nothing of it was kept. A second `pre-compact` hook that starts for the same session at the same moment does nothing, and the hook ends after 25 seconds at the latest (12 in Cursor).

## 1.0.233

- **The team lists say when they can't filter by tags.** `team_docs`, `team_tasks` and the other `team_` lists used to ignore `tags` and give you everything. Now you get an error that says so: leave `tags` out, or look for the words with `memory(action="search")`.
- **A list of exactly 1,000 items is called complete.** A filtered list of that size used to say that there may be more.
- **`doc_type="on-call"` works like `on_call`.**

## 1.0.232

- **Lists and memory search keep private and team items apart.** With `is_personal=false`, lists of docs, diagrams and tasks could still show your own private items, and lists of events and nodes and `memory(action="search")` ignored the filter. Each now gives only what was asked for, and says so when it stopped before it had looked through everything. A memory search with `is_personal` reads up to 3 pages of matches, and each page is paid as a search.
- **A list no longer ignores a filter it can't apply.** Filters by type, status, priority, date, words, scope or plan are applied, or the call gets an error that names the filter and lists the ones that work. The same goes for a status, a priority or a doc or diagram type that does not exist. `sort`, `session_id` and `client_name` are still ignored by lists that have no use for them. Events and nodes can be listed by date, and `status="completed"` works for todos and tasks.
- **Tasks can be listed by priority.** `priority="medium"` includes tasks made without one, which are shown as medium.
- **`team_tasks` lists the tasks of every project in the workspace,** not only those of your default project.

## 1.0.231

- **Cursor shell commands.** A completed command no longer creates a failure report just because its output contains an error message.
- **Search tasks by title or content.** Use `memory_read(action="list_tasks", query="licence")` to find a task even if it would be outside the first page. The search ignores case. Page counts reflect the search and any project, status or date filters you set.
- **Checks remember the right folder.** A run in `app ui` can no longer change how a later check in `app&ui` runs.
- **Session hooks report the client and branch more reliably.** See [data handling](https://github.com/contextstream/mcp-server/blob/v1.0.231/docs/data-handling.md) for what the hooks send, which settings control them and what stays on your machine.
- **A check that can't work remotely is no longer sent every time.** A test that needs a database on your machine, or the network, fails remotely for that reason alone. `run` noticed, ran it again on your machine and then forgot it, so each call of that test ran twice. It now keeps the command on your machine for a day, in the repository's other worktrees too, and the line before the local run says so. A command that also had good remote runs within the last week may get a second try first. When the remote machine itself was in trouble, for instance out of memory, the next call asks again as before.
- **The same command in two packages of a repository is two checks.** `run` kept one time for `npm test` in the whole checkout, so a quick package kept a slow one's tests on your machine, and a slow one sent the quick ones away. It now keeps a time for each folder. The last run in a worktree also counts after you have removed that worktree, so the next one starts with it.
- **`time cargo test` goes where `cargo test` goes.** `run` took `time` for the check's own program, so it looked neither at your build cache nor at how long such checks take on your machine.
- **`run --tests-here` no longer builds tests that can't run on your machine.** A test program looks for your checkout at the path where it was built. Some machines don't let `run` put the checkout there, and the first run found that out only after the whole remote build. The service now says the path before it compiles, so `run` stops there and says how an administrator can have that path lead to your checkout. If it already leads to another one, you read to which.
  - With `--no-run` among cargo's arguments the test programs come back all the same. None is run, and `run` prints the command that starts each one.
- **`run --tests-here` keeps the test programs of several packages.** Testing another package in the same checkout removed those of the first from `target/take-back/`. The folder now keeps the ones your last runs used, up to 2 GB.

## 1.0.230

- **A check runs on your machine when the files of another Git repository are in the checkout.** That is a submodule that is checked out, or a clone inside your project that Git does not ignore. Its files belong to the other repository and are not part of what is sent. You read which folder it was. Worktrees of the same repository, as agents make them, do not count. The editor's verification gates let such a checkout through, because it can have no receipt.
- **When a checkout is not sent, `run` says why.** It names a file that is over the size limit or a setting that turns snapshots off. Before, it only said that the checkout could not be described. The `check` tool now also names the command that your agent should run instead.
- **A change to a file whose name is not UTF-8 keeps the check on your machine.** Linux allows such names, and what is sent holds names as text.

## 1.0.229

- **`check` and `verify` look at the checkout your agent works in.** `check` always ran for the folder where the session had started, and so did a `verify` that named no folder. An agent that had moved into a git worktree got the answer for the first checkout: its change could break a test, and `check` still said that all had passed. A call now names the folder (`cwd`, as an absolute path), the checkout around that folder is the one that is checked, and the answer ends with it: `[checkout: /home/you/shop-fix]`.
  - Nothing is guessed any more. A call from Claude Code that names no folder is asked to name it. Codex says its folder with every call by itself. For other clients the session's folder still counts when the repository has no other checkout on the machine.
  - The folder may belong to another repository where ContextStream is on. The check then runs under the workspace that folder is linked to, also remotely for `verify`, which kept such checks on your machine. A folder where ContextStream is off is never checked.
- **Your agent reads what the command printed.** Some clients show their model only the data beside an answer. In Claude Code a passing `npm test` was a line of JSON, and in Codex a failing one came without the failure's text. Coding agents now get the text of `check` and `verify` alone, also when the check failed or did not run. In it, `verify` lists each command with its folder, where it ran and how it ended, and a shortened failure keeps the line with its exit code.
  - Programs still get both parts, with two new fields: `checkout`, and `reason` when the check did not run.
  - Migration: a program that gives a coding agent's name as its `clientInfo.name` and reads `structuredContent` should give a name of its own.
- **`verify` no longer counts a refused call as a failed check.** When the service turned a command down, for instance because too many had been started within a minute, `verify` could report that your check had failed. It now runs that command on your machine.

## 1.0.228

- **On Linux, the watcher leaves the system's file watches to your other programs.** Linux allows each user a limited number of watched folders. The watcher that sends your edits took one for every folder of every linked project, also in `node_modules`, `target` and `.git`. With a few large projects, or with a home folder linked by accident, none were left, and editors and dev servers no longer noticed changed files. The watcher now takes only the folders that your index reads: what your ignore files leave out and separate checkouts inside a project get none.
  - It takes at most a quarter of what the system allows one user, and never more than 65,536. When your projects have more folders than that, the log says so once, and the rest is covered by a full scan of those projects about every ten minutes. Such a scan sends only files that changed.
  - When a folder with files in it is moved into a project or unpacked there, those files are sent right away. Before, some waited for the next full scan.
- **A home folder, a temporary folder or the root of the disk is no longer watched as a whole,** also when it was linked as a project. The projects in it are. This holds on every system.

## 1.0.227

- **`init` answers sooner, most of all after a compaction.** Once the session was set up, `init` asked for the state of your index (on a hosted connection), for the session to restore and for the messages that wait, one after another. It now asks for them while the session is being set up. An answer that can be out of date by then is asked for again: an index that was not ready yet, a checkout that was not confirmed yet, or a session that was not found.
- **In Codex, messages are found by the id Codex gives a session.** The request for waiting messages named only the connection's session. A message sent to the session under the name its hooks use could stay unseen until ContextStream had linked the two.
- **A build whose files you use right away runs on your machine.** A build that runs remotely leaves its files there: its output comes back, `dist/` does not. After a remote `npm run build`, the second half of `npm run build && npm run deploy` published the `dist/` of an earlier build, or found none. The Claude Code hook now reads the whole line first. When something on it may use what the build leaves, the build and the checks after it stay on your machine. When nothing does, they go together, so on `npm run build; npm test` the tests find the new files. A browser suite whose pictures or report the same line looks at stays on your machine too.
- **The last line of a remote build says where its files are.** It reads `[ran remotely: 5.0 s; the files it built are there, not here: ...]` and says how to have them here. A Playwright suite and a run with `--coverage` say the same of their report, and so does the answer of the `check` tool.
- **A command that remote checks turn away stays on your machine at once.** The list of commands the service takes could not say "but not with `--write`". So `biome check --write .` was sent, declined and then run on your machine, about half a second later. The list can now also name what is never taken, and such a command runs here right away. This takes effect once the service sends that part of the list.

## 1.0.226

- **Messages wait when something else answers for ContextStream.** A parked domain, the sign-in page of a hotel network or a proxy can answer every request with a web page and "200 OK". Hooks took that for a saved message and sent it to nobody. A web page now counts as "not reached": the messages of a conversation wait on your machine and are sent in order once ContextStream answers.
- **An outage no longer uses up a message's tries.** A message that was refused 12 times is given up. Tries without a connection, or with a gateway's "no server" answer, counted too, so a long outage could lose the first messages. They no longer count. A message that a firewall's web page refuses is tried again too, up to 12 times, instead of being given up at once.
- **A web page in the service's place no longer empties the list of remote tools.** Remote checks could answer "no hosted tool of this account takes the command" for up to five minutes after the service was back, and checks you typed could stay on your machine until a ContextStream tool was used again.

## 1.0.225

- **An HTTP server answers each tool call about 11 ms sooner.** With the 2026-07-28 version of the protocol, the server described all of its tools again for every `tools/list` and `tools/call` before it did anything else. It now has them ready, one set for each kind of connection. A local install over stdio always had.
- **A hosted search asks your machine to refresh your checkout, whatever others just asked for.** On the older versions of the protocol, one such request a minute stood for all callers: the others were told that theirs was already under way. Each caller and checkout now has their own, and a request that failed is made again with the next search.

## 1.0.224

- **What was done while you did not want a conversation saved stays out of the journal upload, also when you change your mind at once.** If you said "don't save this" and then "save it again" before an upload was due, the next upload still held the tool calls in between: their kinds, times and hashes, never a command or its output. This concerns the session journal, which is off as shipped.
- **An HTTP server that you run yourself takes 32 requests at once instead of 8.** The first tool list of each caller waits for the ContextStream API, so several clients that started together could be told "Server busy". `MCP_MAX_CONCURRENT_REQUESTS` sets another number, as before.

## 1.0.223

- **Tools the ContextStream API defines are also listed over HTTP.** You can call them from a hosted connection when the API runs them without a stream or an attachment. Tools such as `check` still need a local connection.
- **The journal's calls say which conversation they belong to and whether it is saved.** This concerns the session journal, which is off as shipped. Where the workspace's hook rules take it, the journal upload and the hosted hook call at stop name ContextStream's id of the conversation and the session that started it, as far as the hooks know them. They also say when you asked not to save the conversation or have transcripts off. An upload of such a conversation holds no tool call, and what waited meanwhile is not uploaded later. With other servers both requests are what they were. `docs/data-handling.md` has a section on it.

## 1.0.222

- **With conversation saving switched off, or for a conversation that you said not to save, hooks no longer store the text of an error.** The text of a failed tool call or turn can quote what a command printed or what a file holds. The event now says which tool failed and the kind of error, such as `permission`, `timeout` or `exit_1`.
- **The hosted server no longer takes its own folder for yours.** A `context` call that named no project and no folder was answered with "No ContextStream project matches /app", and advice to create or link one. That is the folder the server itself runs in. The answer now says to pass a `project_id` or choose a project. That holds for every tool now. Local installs still go by the folder they run in.

## 1.0.221

- **What you say about saving a conversation holds for that conversation.** Tell your agent not to save it, or to save it, and it passes that on once, with `save_exchange` on a `context` call. That used to hold only as long as the server that heard it remembered it, and the hooks never heard of it: where they are installed, they went on saving what was said. ContextStream now keeps your word with the conversation. It holds after a restart, after a compaction and in your other clients, and the hooks go by it.
  - "Do not save" means that nothing said from then on goes into a transcript, into notes or into a hook's event, and that no title is made from it. What was saved before stays until you delete it. What is said meanwhile stays out, also if you have the conversation saved again later.
  - The answer says what became of it, in a line that begins with `[SAVING]`.
  - Where one local server serves several chats of an editor, "save it" now counts for the conversation it was said of and no longer for all of them. "Do not save it" also counts for a call that names no conversation, and the answer says so.
  - `docs/data-handling.md` has a section on it: what it covers, what it does not, and where it is kept.
- **What agents are told about saving is what holds.** Three texts that they read said that saving conversations is off by default. It is on by default, as `docs/data-handling.md` has said, and they say so now.
- **`docs/data-handling.md` names coaching turns.** They are off by default, and `CONTEXTSTREAM_COACHING_TURNS=1` turns them on. None is made any more of a conversation that you said not to save.

## 1.0.220

- **Hooks replace access tokens in captured text before sending it.** Tokens with an issuer's own mark, JSON web tokens and private key blocks become `[redacted-credential]`.
- **A Codex session is one agent in the Agent Hub.** It stood there twice: its hooks named it by Codex's id, the tools by another one. Each subagent was one more card, often one that said nothing. The tools now name the session as Codex does. A subagent names itself and the session it works for, and stands inside that session's card. The hosted server does this for you; a local install does it from this version on. There, a message from another agent also no longer comes twice, once from the hook and once with a tool's answer.

## 1.0.219

- **With conversation saving switched off, hooks no longer store the text of replies.** Nor do they store what a notification says, or what a permission request or a failed tool call was given. `docs/data-handling.md` says what a hook's event can hold.
- **Reply texts that hooks store have ContextStream keys masked, as transcripts do.**
- **A search right behind an edit finds the edit.** Where hooks are installed, the hook ahead of a ContextStream search waits until what was just changed is uploaded. An edit is uploaded by a process of its own. A search that came before that process had begun saw nothing to wait for and searched the old text: 4 times of 30 in a test that edits a file and searches at once. The hook now looks once more when it finds a change that something else is uploading, and waits for that. The same test then found the edit 160 times of 160.
- **The hook ahead of a search has less to do.** It read the list of changed files five times and looked up the folder's settings, also when nothing had changed. It now reads the list twice and stops there: 29 instead of 52 ms with a list of 770 kB, and 11 instead of 17 ms with a short one.

## 1.0.218

- **An update in the middle of a session loses no call.** A local install fetches a new version in the background and goes on as that version without a restart. What your client had sent at that moment could be lost: the call got no answer and no error, and the client waited. The new version now takes over once everything that was asked is answered, and it answers what comes in meanwhile. It waits for an upload to your index and for a sign-in in the browser that is under way, ten minutes at most.
  - The session goes on as it was. After such an update the server began a new one by itself, and a choice not to save the conversation (`save_exchange: false`) was gone, so later exchanges could be saved again. The new version now knows that choice, the session's workspace, project and folder, the run that `progress` reports, and whether ContextStream is off in that folder.
  - The version that is replaced does this. It holds for updates from this version on, not yet for the update to it. On Windows an update takes effect with the next start, as before.
- **A second `init` keeps your choice not to save a conversation.** Agents call `init` again in the middle of one, after a compaction for example. That forgot `save_exchange: false`, and later exchanges could be saved again. The choice now stays until you say otherwise, or until `init` names another session.
- **Help a person decide.** `questions(action="rank", question="...")` puts tickets, todos, docs, decisions, a repository's issues, a decision table, rows of your own or two to eight named options in order. Each item has a verdict, a reason and the records of the workspace it rests on. `ranking` reads one again, `rankings` lists the recent ones, and `suggestions` says what the workspace could decide next.
  - `choose` saves the person's choice as a decision, with the other options and why not. Without a `title` it only shows what it would save. With one it needs `team`: true for everyone who reads the project, false for the person alone.
  - A ranking is private to the person until `share` shows it to the project. Nothing is shared when it rests on something not all of them may read.
- **A question to a person can carry its choices.** `progress` takes `options` and `recommended` in `waiting`. The person sees a card and answers with one press.
- **The card ahead of an edit names decisions first.** It shows each decision with its id, leaves out those that no longer stand, and gives the reason where the server sends one.
- **Agents say whether they followed a decision.** `memory(action="decision_action", decision_action="kept"` or `"broken", decision_id="...", reason="...")`, with the pull request's address in `url`. People see it on the decision's page. It changes nothing of the decision itself. The card ahead of an edit asks for it.
- **`questions(action="tables")` counts as a read** in the hooks.
- **The hooks' rule reports are documented, and one switch ends them.** Where hooks are installed, the hook before a tool call reports which ContextStream rule it applied and whether it was kept, with the tool's name and, for ContextStream's own tools, the action called. It sends no message, no other arguments and no paths. `docs/data-handling.md` and setup's privacy notice did not name these reports, and `CONTEXTSTREAM_ACTIVATION_EVENTS=off` did not stop them. Both now name them, and the switch ends them. The rules themselves work as before.

## 1.0.217

- **A recall no longer waits for its evidence at the end.** `session(action="recall")`, `session(action="ground")` and a full `context` look for decisions and documents beside the recall, and then ask the API for the passages of them that you may see. That last request waited for the recall, though it needs nothing from it. It now goes out as soon as the decisions and documents are known. `ground` also read other agents' messages, your feeds and the last commits one after the other at the end; they are read beside the recall now. An answer holds what it held before, in the same order.
- **A code search no longer waits for your linked repositories.** A question that held a word such as `branch`, `tag`, `commit`, `diff`, `review`, `merge` or `repo`, if only inside another one ("stage", "report"), was also asked of the pull requests, issues and commits of the repositories linked to your workspace. That began once the results were in, and the answer waited for it, up to three seconds. Such words no longer ask them. A question does that names what they hold: a pull or merge request, `PR 12`, `MR !12`, `#12`, an issue number, a commit id, or a link to one of these. They are asked while the search runs, and hold its answer for a quarter of a second at most; an answer that went out without them says so. `include_vcs: true` asks them for any question and waits for them, as before, and `include_vcs: false` never does. A row of theirs now says what it is and which repository it comes from.

## 1.0.216

- **`graph` answers about a file when you send its path.** `graph(action="dependencies")` with a path and no `target_type` asked for a function of that name, found nothing, and called the file "likely low-risk" to edit. A path is now asked for as a file. `impact` and `usages` did the same with paths that begin with a capital letter, such as `App.tsx`. When the graph holds no link for a target, the answer now says that this does not show that nothing uses it.
- **`workspace(action="get")` and `project(action="get")` always read from the API.** They show the name and details as they are now, also when somebody changed them elsewhere a moment ago.

## 1.0.215

- **A code search sends one request.** Once its results were in, a search made up to four look-ups of its own in the code graph for the files it had found, and each of them used credits. It now asks for its results and nothing else, which also makes it faster by one round trip. What a file depends on, and who uses it, is one call away: `graph(action="dependencies")` and `graph(action="usages")`.
- **A local install no longer reports each tool call.** 1.0.214 sent ContextStream a short report after every tool call of a local install: the tool's name, how long it took, whether it failed, the workspace and project ids, your client and its model where known. It held no message and no arguments, but `docs/data-handling.md` did not name it and `CONTEXTSTREAM_ACTIVATION_EVENTS=off` did not stop it. It came back by accident, as a side effect of a repair; 1.0.47 to 1.0.213 did not send it. It is gone, and a test now holds everything a local session sends to the calls' own requests and to what the document names.
- **The watcher no longer scans the same folders over and over on a busy machine.** When the system drops file events, a folder has to be scanned in full to find what changed. 1.0.214 marked every watched folder for each dropped event and scanned it again within seconds: on a machine where builds run all day that came to 1,138 scans of 24 folders in ten minutes, one processor kept busy, and not one changed file found. Now only the folders that missed something are marked, and a folder rests between two scans: ten seconds at first, longer each time while events are still being dropped, ten minutes at most. Files you edit meanwhile are sent at once, as before. And the list of changes is saved once a second, where it was up to 17 times.

## 1.0.214

- **Asking a tool its version starts nothing that a repository brings along.** Before a remote check, some tools are asked their version in your project's folder. A version manager starts the program that a file there names, so a cloned repository could have had one of its own started. They are now asked in a folder of the client's own that holds the plain versions your project names and nothing else of it, so a version manager still answers for your project. Asking mise no longer installs a version that is missing.
- **Two calls less on every turn for an account in a team.** `init`, `context` and `session(action="ground")` asked for the team's priorities and searched the topics of teammates' transcripts, the second with your message. The API has neither route: both always answered "not found" and showed nothing. They are no longer asked. `memory(action="team_transcript_topics")` is unchanged.
- **The privacy document names the searches with your message.** `docs/data-handling.md` lists the three searches that `context` starts with it, and that these do not say whether transcripts are off. A test now lists every call that carries your message, so a new one cannot be added unnoticed.
- **A run stands on its agent's card.** With Claude Code on the hosted server, the work an agent reported with `progress` stood in the Agent Hub beside the agent, as a second one. The report could only name its connection. It now names the session that connection gave with `init` or `context`.
- **An agent is listed under the client it runs in.** The Agent Hub showed a Codex session as "Claude Code", and so a session in Droid, Copilot CLI, Gemini CLI, Qwen Code or Kimi Code: their hooks named the shape of answer they take, which is Claude Code's. They now say who they are too.
- **An answer in a person's own words reads as one.** Agent Hub lets people type an answer to a question that offers choices. The agent was told that they ask for more before they decide. It now reads that they took none of the choices and that their note says what they want.
- **A repository with SHA-256 ids is not checked remotely any more.** Its last commit was taken for an empty one, so a remote check ran there on no files, and one that finds nothing to complain about passed. Such a check now runs on your machine.
- **A remote check gets each changed file as a commit would have it.** Where the index has a file with CRLF line ends, `git add` leaves them, whatever `core.autocrlf` or `text=auto` say; a check was sent LF. Where git is told not to look at the mode of files (`core.fileMode=false`, as in Windows folders under WSL), every changed file was sent as one that can be run, and on Windows a changed script as one that cannot. A changed link on a disk without links was sent as a file. A test now compares the snapshots of random changes with what `git add -A` makes of them.
- **A tool call no longer waits for what the one before it had just read.** On a local install, since 1.0.47, every call that named a project first asked the API for that project, and `init` and `context` ended with waits for your account. The server now knows a project for five minutes and your account for one. Together with the two calls above, a full `context` makes nine requests where 1.0.213 made thirteen, at most two of them one after the other where it was five, and took about half the time when we measured it. Searches, recalls and lists are asked for every time, as before.
  - The hosted server now does the same for people who signed in through the browser. It already did for those with an API key.
  - What is known belongs to one credential, and another one never sees it. The API checks that credential with every request, and refuses the request when the credential was revoked.
  - A project that was deleted or moved is asked for again as soon as the API refuses it. A note, doc or task for it is never written to another project instead.
- **Memory search puts a document first only when your question names it.** Every search also compares the question with the titles of the newest documents, and two or three common words were enough to place a document before the closest memory. The question now has to name at least half of the title's words, or the title more than half of the question's. A document that shares fewer comes after the closest memories, and only where you have so few documents that all of them are compared. The two lists of documents that a search reads are asked for side by side.
- **The watcher writes to your disk only when something changed.** When many files change at once, as in a build or a branch switch, the system drops some of the watcher's file events, and it then marks every folder it watches for a full scan. It saved its whole list of changes once per folder each time, also when all of them were marked already, and once per changed file. On a machine with 47 watched folders that came to 275 GB in five hours. It now saves once for all folders and all waiting files, and files in folders such as `target` and `node_modules` take no place in its queue.
- **Charts, archive search and exports work for people who signed in without an API key.** On the hosted server, `chart`, `async_job` and `memory(action="search_archive")` told them that they have no access to their own workspace. The API is now asked with their own sign-in, at every call.
- **A change the watcher missed during a full scan is found by the next one.** When the system drops file events, the watcher scans the whole folder. Events dropped while such a scan was running counted as covered by it, though the scan may have read the file before it changed. The index then kept the old text until the file's next edit. The watcher now scans once more.

## 1.0.213

- **A session stays one agent after its context is compacted.** `init` and `context` now send your editor's session id beside the ContextStream one, so other agents and the Agent Hub no longer see a second agent for the same session. A server that has only started does not count as an agent.
- **Messages from other agents reach the one they are for.** A message that arrives while a Claude Code subagent works waits for the main agent; the subagent sees a copy only of one that stops the work. A message that came with `init` or `context` is not shown again at the next tool call. `coordination` says when a message reached no agent.
- **What you asked is not shown as your agent's activity.** The first words of your message were sent as the activity of the agent. They are now marked as what you asked, for the title of your own card. With transcripts off, the calls that could keep a title from your words say so: init, context, the prompt hook and the check-in. The searches that context makes with your message do not. `docs/data-handling.md` describes the check-in.
- **Sessions that ended leave the Agent Hub.** `contextstream-mcp watch` went on asking for the messages of sessions that were closed, and the hub showed them at work. It now asks only for sessions whose hooks ran in the last 15 minutes, and no longer holds up what their own hooks ask.
- **A heading in your message is not your agent's name.** A message that began with "# Checkout: ..." named the agent "checkout". Only an agent that was started in a scratch folder takes its name from its brief.
- **A check that you stop ends at once.** When a remote check was stopped, with Ctrl-C or by its caller's timeout, it could run for two more seconds on the remote host, and those were billed. The host now hears of the stop right away, and the command ends two seconds sooner on your machine too.
- **A remote check runs on the files you have, also after a file was replaced.** When a folder, another file or a link had taken the place of a tracked file or of the folder it was in, the copy of your checkout that a remote check runs on could still hold the old file. It no longer does.

## 1.0.212

- **Long answers reach your agent on the hosted server.** Claude Code, VS Code and Codex show their model an answer's structured part whenever there is one. For a long list or record that part is often larger than the client accepts, so the agent got an error or a file in place of the answer. What `memory`, `session`, `entity` and `coordination` read and save now goes to coding agents as text alone, as the local server has always sent it. What only the structured part said is now in the text, on both servers; the entries below name it.
  - An answer of another tool goes out as text alone too when its structured part is larger than 40 KB and the text has something to say. A line in the answer says so.
  - Programs, chat apps and clients the server does not know still get both parts.
  - Migration: a program that gives a coding agent's name as its `clientInfo.name` and reads `structuredContent` should give a name of its own.
- **Messages from other agents show up on the hosted server while an agent works.** A coordination notice that arrives during a call is added to the text of its answer, which these clients did not show.
- **Memory search lists the closest memories first.** Documents that only share words with the question stood before every memory, and a page of them left no room for one. Such a document now comes after every second memory. A hit shows up to 1,200 characters from the passage that answers the question, where it showed at most 400, and the answer names the call that returns a whole record.
- **Recall lists every row it counts.** The text listed half of them, without their ids. Each row now has its id and up to 1,200 characters. The answer says when a part of the recall did not finish in time, and which linked workspaces it read.
- **Long records can be read to their end.** A text that is cut says how much of it is shown and which call returns the rest.
  - `get_plan` shows all goals, steps and tasks with their descriptions. It stopped at 20 tasks.
  - `get_transcript` takes `offset`, `limit` and `max_chars`. It showed 40 messages of a conversation and no more.
  - `entity(action="get")` takes `offset` when a record's fields are longer than one answer.
  - `get_lessons` shows when a lesson applies and what it cost, not only its rule.
  - A long message from another agent says how much of it is shown. `coordination(action="get")` returns it whole, with its sender.
- **The next page holds the next rows.** A list of tasks did not say that there were more than its first 50. The offset it named for events of one type, or with a `limit` above 100, brought the same rows again. An `offset` beside a `query` that names a page was ignored in `entity` lists.
- **A decision says why it was made.** `get_node` and `get_event` show the rationale and the options that were turned down, and `memory(action="decisions")` names those options.
- **A record that no longer holds says so.** A decision, node or event that was replaced, withdrawn or disputed is marked in lists and in its own text, with the reason. A decision that may contradict another one names it with its id, and `create_decision` says whether the decision it `supersedes` was really replaced.
- **An import says what it saved.** `import_batch` named the number of events it was given. It now names those that were saved, and says when some were not.
- **A task and a plan show all they hold:** a task its content, tags, order and files, a plan the reason a task is blocked, and `capture_plan` the id of every task it created.
- **Lists say when.** A listed event, node, task, todo, doc, diagram, transcript, ticket or handoff shows the day it is from. A ticket also shows its priority, due day and labels, and a doc its length. `limit` and `offset` inside the `query` of an `entity` list are no longer ignored.
- **The inbox lists every notice and item.** The text named five notices. Each notice now has the call that acknowledges it, and each item what it says. `coordination(action="agents")` shows what each agent is doing.
- **A record named by its whole id is read at once.** For a node, event, task, todo or diagram, the server first listed 100 records to match the id against. That took longer and needed a workspace. A short id or a title is still matched.
- **`session(action="ground")` names the skills that match and the newest media,** and `session(action="summary")` says what the workspace holds instead of "No summary available."
- **Smaller structured parts, for every client.** Migration:
  - `memory(action="search")` no longer holds `raw_memory_search`. The rows of `doc_matches` hold no bodies, and `resolved_doc` holds the part of the doc that the text shows.
  - `get_transcript` holds the messages it shows, and `messages_window` says which these are. `list_transcripts` leaves the messages out.
  - `list_plans` leaves out `content` and the descriptions of steps. `get_plan` returns them.
  - `get_doc` with a title that several docs share answers with `matches`. Each of them now holds a `preview` and `content_chars`, not its `content`. A call with the `doc_id` of one of them returns it.
- **A refused argument no longer slows the next call.** On a local install with a client that speaks the MCP version of July 28, 2026, a call refused only for its arguments made the next call start a new session, twelve requests before its own. The session is now kept when the API refused nothing and it already has a workspace and a project.
- **`studio`, `questions` and `agents` take less room in the tool list.** They are listed only for the accounts they are offered to, and still carried their whole manuals there: `studio` alone 27 KB. The manuals now come from `help(action="reference", topic="studio")`, as those of the other tools do since 1.0.211. The ContextStudio connector lists no `help`, so it keeps the manual in its list.
- **Lists say what they leave out.** A list of tickets or incidents says that finished ones are not in it and how to list them; "No tickets found." read as if a resolved ticket did not exist. A team list names the workspaces it could not read, and is an error when none could be read, instead of "No team tasks found."
- **`init` with another account's workspace says how to go on.** When a rules file names a workspace the account has no access to, the answer names the account in use and the ways to continue, not only "No access to workspace".
- **A check typed after a `cd` is judged by the folder it runs in.** Claude Code sessions often work in more than one checkout: `cd ../other && npx tsc --noEmit | tail -5`. The hook decided where such a check runs by what it knew of the session's own folder, and kept the time it took for that folder. So a check could run on your machine because another project was installed there, or be sent away because that one was not. The hook now follows the `cd` and decides by the checkout the check runs in, as `contextstream-mcp run` always has.
- **In a new worktree, a check goes where the repository's other checkouts say it is better run.** How long a check took is kept for each checkout, so a new worktree knew none of its own. With its packages installed, every check ran on your machine first, even one that takes minutes there. A check that took more than 20 seconds in another checkout of the same repository now runs remotely from the start.
- **A check asked for with `fresh: true` runs again.** The client left that word out of what it sends, so the remote host still answered an unchanged check from its last result.
- **Remote checks keep your session's limit on open files.** A remote check could hold 1,024 files open, whatever your session allows. A test suite that needs more, such as one that starts many small servers, then ran out of files there and ran a second time on your machine. The client now sends your session's limit when it is above 1,024, and the check gets the same.

## 1.0.211

- **Calls are much faster in current Claude Code on a local install.** In a client that speaks the MCP version of July 28, 2026, every tool call first started a new session: twelve requests before the one it was about. A session is now started once and used for the calls after it, for up to ten minutes. It is started again after `init`, `account`, `workspace`, `project` or `delete`, after a call that failed, and when the folder's link, the default workspace or project, or the key changes. The hosted server was not affected.
- **Messages from other agents could be lost.** When a session was started in the background before a tool call, the messages waiting for the agent were marked as delivered although it was never shown them. They now wait for `init`, `context` or the hooks. If an agent seems to have missed something, `coordination(action="inbox", include_delivered=true)` lists it.
- **The tool list is 40% smaller.** A client that loads every tool schema sends the list with each of its model's calls. The list is now about 116 KB instead of 191 KB, and 62 KB instead of 99 KB with the `light` toolset. No tool, action or argument is gone. (#319)
  - The full reference of `session`, `memory`, `project`, `entity`, `capsule`, `progress`, `qa` and `integration` is in `help(action="reference", topic="<tool>")`, where that of `init`, `context` and `search` already was. For `progress` the topic is `progress_tool`.
  - The descriptions name the values an agent used to be refused for before it knew them: a ticket's priority, a risk's likelihood and impact, a key result's unit, a sprint's dates.
  - `memory_read`, `session_read`, `project_read`, `workspace_read` and `graph_read` list only the arguments a read uses. They still accept every argument they accepted before.
- **A question or a knowledge base entry goes to the session's workspace.** `qa` calls that name no workspace now name the session's. Before, the server chose one of the workspaces you own.
- **A refused argument is a tool result in newer clients too.** Over the MCP version of July 28, 2026 it was a protocol error, which many clients do not show their model. An unknown tool is still a protocol error.

## 1.0.210

- **The `check` tool works again in newer clients on a local install.** In a client that speaks the MCP version of July 28, 2026, such as current Claude Code, the tool was listed, but each call ended with "Unknown or missing tool name". It now runs. Older clients were not affected.
- **The note saved before a compaction says where the work stands.** It holds the end of the agent's latest reply. In a long run it held the beginning, which could be hours old.
- **`remember` can save for the team.** `session(action="remember", is_personal=false)` and `session_remember` with `is_personal=false` save an entry that everyone in the workspace sees. Without it, an entry stays yours, as before.
- **A newer recorded number in setup.** The Remote checks step of `contextstream-mcp setup` shows MachineStream's recording of December 24, 2026: four agents each ran `cargo check` on Ruff at the same time, and the last finished in 13.30 s.
- **A `context` answer is its text.** Over HTTP, `context` sent its text and a structured part with the same content. Claude Code, VS Code and Codex show the model the structured part whenever there is one, and the two copies had to share one token budget, so on the hosted server the context itself was often what got left out. `context` now sends its text alone, as the local server always has, and the text holds everything the model should know. It ends with a line that names the workspace and project it was made for.
  - Migration: `format: "structured"` brings back the structured part with every field. A program that reads `structuredContent` of a `context` answer passes it.
  - The hooks of 1.0.209 and older took a session's change of project from the structured part. With a newer hosted server they keep the project that `init` named, until you update.
- **Decisions and notes stay in the context.** The default, short form of the text kept the workspace, project and memory lines of the context pack and dropped its decisions, notes, tasks, issues and places in the code. It now shortens long entries, and leaves out only what the answer already shows in a block of its own.
- **A tight budget leaves out whole blocks, the least important first.** `max_tokens` could keep a heading and drop what stood under it, for example the prior work found for your message. Lessons, preferences, rules and prior work are now only shortened, and one line names what was left out or cut. Long coordination notices are shortened before anything is left out for them; `coordination(action="get")` returns a whole one.
- **What only the structured part said is now in the text:** parts of the context that did not finish in time, entries queued for the session with `instruct`, warnings, and, once per level, that the session's context is getting full.
- **The budget's exact token report** is no longer missing from about one answer in eight. It holds the two counts, without their difference and ratio.
- **File changes are no longer missed when the system's queue of file events runs over.** The watcher now scans the affected checkouts in full, so the changes that were lost are found again.

## 1.0.209

- **Lists show the team's items in personal mode too.** `list_docs`, `list_todos` and `list_diagrams` left out the team's items when the session was in personal mode, and in team mode `list_todos` left out your own personal ones. Without `is_personal`, a list now shows both. State `is_personal` to see only one kind.

## 1.0.208

- **The card ahead of an edit now arrives.** Before an agent's first edit of a file in a session, the hook shows what the change affects: the risk, the files that depend on it and the tests that cover it. The hook gave up its look-up after 150 ms, most answers take longer, and the file then counted as shown. It now waits up to 600 ms (`CONTEXTSTREAM_EDIT_SAFETY_CARD_WAIT_MS`, 100 to 3000), and a file without an answer gets its card with a later edit. When no answer comes, no edit asks again for a minute. The card now also works in a session that runs in a folder inside the project. It costs no credits on ContextStream's servers. `CONTEXTSTREAM_EDIT_SAFETY_CARD=0` turns it off.
- **The card also comes with an API key limited to one workspace.** Its look-up was refused with such a key. The `graph_read` tool still does not accept one.
- **Agent Hub.** An agent on the hosted server is shown by its own client and by its name as it was written.

## 1.0.207

- **Checks without a result.** The `check` tool, and the check of the projects that use a contract, no longer count a remote run as passed when its answer does not say how it ended. They say that the result did not arrive and which command to run.
- **Your client's name on the Agents board.** A session that starts with a tool call, before any `init`, now shows the name of your client instead of "Agent".

## 1.0.206

- **Checks that must not run on this machine.** `contextstream-mcp run --remote-only -- <command>` never runs the command here. A remote result keeps its own exit status. Without one, it says why in one line and exits with status 78.
- **Why a check stayed here.** `contextstream-mcp -v run -- <command>` says why a command runs on your machine, for example `running it here: its last run took 3.1 s here`.
- **Wrappers that turn a command away.** A quick local run that ends with status 75, 78, 126 or 127 no longer counts as a fast check, so the next run of that check is offered to the remote service again.
- **`run --tests-here`.** On a machine that can't run the tests it takes back, `run` now says so before the next build, not after it.
- **Results that were cut off.** A remote run whose answer ends without an exit status is now reported as cut off, not as passed.

## 1.0.205

- **Sessions on the hosted server go on after an update.** The hosted server now remembers which workspace and project a session is in, also when another of its processes answers the next call. In 1.0.204 such a session had to run `init` again before it could save. The server asks for this under your own sign-in, so only you can continue your session. If it can't be told, a save that names no workspace is still refused, and never goes to another workspace. Local installs work as before.

## 1.0.204

- **Renewed sign-ins on an HTTP gateway.** When a client that signs in with OAuth renews its access token, it keeps its session's workspace and project. In 1.0.203 it lost them and had to run `init` again. The session belongs to the account the API names for the token, so another account still can't open it. Local installs and API keys are not affected.
- **Saves after an HTTP gateway restarts.** When a client's session was opened before a restart, or on another server process, a save that names no workspace is refused and says to run `init` or pass `workspace_id`. It used to go to the account's default workspace without a word. Reads and local installs work as before.

## 1.0.203

This release contains security fixes. We recommend that everyone updates.

- **Keys in a project's `.mcp.json`.** The hooks use a ContextStream key and address from a folder's `.mcp.json` only when Git lists that file as untracked, so it is your own and did not come with the repository, or when it names the account saved on your machine. Otherwise they use your saved account. If you keep a separate key in a committed `.mcp.json`, or in a folder that is not a Git checkout, the hooks no longer use it: sign in with that account, or keep the file out of Git.
- **Files outside your project.** Search results, `skill import`, Studio attachments and contact files, a session's brief and mirrored documents are read only from the project itself. A link that leads out of the project, or to a file that holds credentials, is not followed. `setup` no longer writes a project's files through a link that leads out of it, and says so.
- **Reading a repository.** Git is asked only about a real checkout, never about a folder inside it that merely looks like a repository. When a session starts, tool versions are asked in your home folder and not in the repository. Desktop notifications treat names as plain text.
- **Self-hosted HTTP gateway.** `contextstream-mcp http` now listens on `127.0.0.1`. To reach it from other machines, set `--host`; every caller then needs its own API key or token, unless you set `MCP_HTTP_REQUIRE_AUTH=false`. A caller's own credential is always the one used, and the gateway's own is never used in its place. Web pages of other sites can't call it. If a proxy in front of it changes the `Host` header and you use it from a browser, set `CONTEXTSTREAM_PUBLIC_MCP_ORIGIN`.
- **Hosted sessions.** A session belongs to the credential that opened it. Requests with refused credentials can no longer take every place at once.
- **Tools that always failed.** `reorder_tasks`, the Notion page and database actions, Slack `sync_users`, `team_activity` and `workspace bootstrap` work or say what to use instead.
- **Input that was dropped.** A task's `due_at` is saved. A malformed `plan_id` or `workspace_id` is refused instead of ignored. `skill import` refuses `dry_run`; before, it imported the skills.
- **Answers that were wrong or named nothing.** `team_members`, active reminders and a decision search without a match now say what is true. Integration lists and several graph answers name what they counted.
- **One bad line no longer ends the session.** The local server answers a line that is not UTF-8 with an error and reads on.

Thanks to the security researchers who reported two of these problems to us privately.

## 1.0.202

- **How long the session journal is kept.** Once nothing was written to a session's journal for 7 days, the hooks now remove it, also where the journal is switched off again. Before, file paths and full commands stayed until you deleted them. The hooks look once a day, when a session starts or you send a message. Only the session's counts stay, for 180 days more, so a session you resume later goes on counting where it stopped. To clear everything at once, delete `~/.contextstream/journal`. The journal is off unless you turn it on.

## 1.0.201

- **Session journal.** A command whose end the hook did not see is now recorded without a result: one that still runs in the background, ends in `&`, was interrupted, or never ran because a `cd` before it failed. Before, it was recorded as passed or as failed.
- **Workspace hook rules.** The rules now hold in every folder of the checkout they were fetched for. Before, they stopped working after a `cd` into another folder. When a workspace's rules ask for it, the journal upload also says which runs the session reported and how each command of a line ended, and it can go out every few seconds instead of once a turn. The upload holds each command's class, result and hash, never the command line itself. The journal and the rules are off unless you turn them on. `docs/data-handling.md` lists every field.
- **Open requirements.** `progress(action="get")` lists what is still open of what a person asked of a run, when the server has such a list.

## 1.0.200

- **Remote checks after a broken connection.** When the connection to a remote check broke and its machine did not answer the first time the client came back, the client gave the run up and started it again, although it was still running. It now keeps trying for up to 45 seconds and picks up the same run.

## 1.0.199

- **Remote checks that pass are not run twice.** When a remote test run passed but printed that an environment variable is not set, `contextstream-mcp run` started the same tests again on your machine. It now looks for that variable in your environment and in the `.env` files of the command's folder and the folders above it in the repository. If it isn't there, the remote result stands, because the same tests would be skipped on your machine too.
- **Quotes after `run --`.** A command such as `contextstream-mcp run -- go test -run '^(A|B)$'` ended in a shell syntax error. The words after `--` now keep their text. To use a pipe or `&&`, put the whole line in quotes.

## 1.0.198

- **Messages between your agents.** The `coordination` tool can list your agents on all your machines (`agents`), give one a title or a role (`set_title`), and send a message to one agent, to a role or to all of them (`send`). `route_preview` shows who would get a message before you send it, and `messages` shows messages with their replies. A notice counts as delivered only once it has been shown, so one that never reached the agent is offered again.
- **Team coordination, off by default.** A workspace owner or admin can turn it on with `coordination(action="settings")`, and each person chooses there what teammates see of their agents. Teammates never see each other's conversations.
- **What these messages need sent.** The hooks, the local server and the headers for Claude Code's hosted connection now say which machine and agent a request comes from: a random machine ID, the operating system and a name for the machine. The name is the one you set in `CONTEXTSTREAM_DEVICE_NAME`, or else a neutral one such as "Linux 550e"; the hostname is not sent. `CONTEXTSTREAM_AGENT_TITLE` gives an agent a title with spaces. `docs/data-handling.md` lists every field.
- **Conversations that can't be saved.** When your account can't save to the workspace or project a folder uses, the prompt hook now says so, and reminds you after a week if nothing has changed. The session keeps its latest 64 messages on your machine and sends them with its next prompt once your account is let in. A session left alone for a day drops them. Before, each message was dropped at once and nobody was told.
- **Shorter transcript searches.** `search_transcripts` no longer returns each matching conversation in full, which could come to several megabytes. Each match has its title, ID, dates, message count and a quote. `get_transcript` reads one conversation.

## 1.0.197

- **Sync after a project is deleted.** When a project was deleted, or your access to it ended, while files from a folder were still being indexed, the sync client could keep asking about those files every two seconds and never stop. It now waits at most two minutes for indexing work the server no longer has. If the project still exists, the files are sent again. If it doesn't, the folder is tried again only every 10 to 30 minutes.

## 1.0.196

- **Faster shell commands.** The hook that decides whether a shell command can run remotely now prepares each command pattern once per line, not again for every part of the line. It keeps up to 32 patterns this way. In a test of that step alone, with 30 patterns, a plain command took about 10 ms instead of 40 ms, and a line of four commands about 10 ms instead of 100 ms. Which commands run remotely is unchanged.

## 1.0.195

- **Session end without a session file.** When the session file is missing or unreadable, the session-end save sends the final reply with no start time instead of an empty one, so the save is no longer rejected. That reply is scrubbed and capped like other saved messages.

## 1.0.194

- **Session saves.** When some messages in a session have no time, the session-end and pre-compact saves send them without one instead of an empty value, so the whole save is no longer rejected.

## 1.0.193

- **Remote checks in every folder.** When the hosted-tools catalog lists no tools for one folder's workspace, only that folder's run uses the empty list. The hints file every folder shares keeps the account's own list, read without a workspace. Before, one folder bound to a workspace the key could not read turned remote checks off in every folder on the machine until the list was read again.

## 1.0.192

- **Stop retries.** When a checkout read timed out before a printed block, a retry on the same turn gives a fresh read up to 50 ms. This leaves more time for the reply. Local results separate checkout and request time.
- **Workspace hook rules.** Prompts can renew active rules in the background halfway through their lifetime. Expired rules remain inactive.
- **Graph impact.** `graph_read` and `graph` now accept `changed_files` for `impact`. Results follow input order and identify any failed paths while keeping the successful results.
- **Plan steps.** New plans accept numeric step IDs and whole numbers sent as text for step order. Invalid steps now identify the item and field to correct.

## 1.0.191

- **Saving messages.** The prompt and Stop hooks now ask the server for a minimal reply when they save transcript messages, so each save sends less data back. Servers that do not support this keep replying as before.

## 1.0.190

- **Shell results.** An interruption, an explicit failure or a nonzero exit code now prevents a successful command entry even when the host reports the result through a success hook.

## 1.0.189

- **Stop hooks.** Hosted calls can run alongside checkpoint and indexing work within the existing deadline. With workspace rules and the local journal enabled, the journal records the time and outcome of each Stop, including skipped calls and whether a block was printed.
- **Workspace command classes.** A class can require a numeric result. The hook detects quantities locally and keeps only the class label.

## 1.0.188

- **File impact analysis.** `graph_read` and `graph` now accept `file_path` for `action=impact`, with `target_id` taking precedence when both are supplied.

## 1.0.187

- **Remote checks stay on through a refused or unreachable catalog.** When the hosted-tools catalog answers 401 or 403, or cannot be reached, the list read before for the same caller stands and is asked again later, so commands keep running remotely instead of falling back to the local machine. A refusal never clears the saved command hints.

## 1.0.186

- **Hosted Stop calls.** The hook now reserves time for the response when Git is slow. It sends the exact checkout ID when available and omits it when the lookup times out. The overall deadline stays the same.

## 1.0.185

- **Background transcript upload.** The prompt and Stop hooks save messages locally and send them in the background, so a slow transcript upload no longer delays the next turn.

## 1.0.184

- **Faster hooks in long sessions.** The prompt and Stop hooks now read only what was added to the session file since their last run, keeping them fast as sessions grow.
- **Session files with invalid text.** A line that is not valid UTF-8 no longer hides later setup or file edits from the hooks.

## 1.0.183

- **Hosted Stop calls.** After a hosted call, the Stop hook saves its checkpoint while checking for file changes. It still waits for both tasks to finish before returning.

## 1.0.182

- **Workspace-scoped hooks.** Hook project and checkout selection stay within the configured workspace, so a folder that does not match it no longer picks another workspace's project.

## 1.0.181

- **Optional workspace hook rules.** Workspace hook rules can classify commands locally, send selected journal fields and relay a hosted answer at stop. They are off by default.

## 1.0.180

- **Optional local session journal.** Set `CONTEXTSTREAM_SESSION_JOURNAL=on` to keep a record of tool use on this computer. It is off by default.
- **Read your local session history.** `contextstream-mcp journal show` prints the journal, with options for one session, the last N entries, and JSON lines.
- **Your project pin stays in place.** If you run `link --pin` while setup is still indexing, the indexer can no longer switch the folder back to the previous project.

## 1.0.179

- **The editor helper keeps itself up to date.** Once a day, when a hosted session starts or you send a prompt, the helper checks for a newer release. It updates a copy you installed yourself in the background; for a copy installed for the whole system, the interactive command asks first. Set `CONTEXTSTREAM_DISABLE_SELF_UPDATE=1` to turn this off.
- **An update that was interrupted finishes at the next check.** If the machine slept or the editor closed while the helper was refreshing the editors after an update, the next daily check completes that refresh before it looks for a newer release.
- **Hooks stay with your session's account and project.** When you change accounts or projects, the hooks no longer reuse an earlier transcript or send messages queued for the previous one to the new destination.

## 1.0.178

- **A prompt stays in the session's transcript even when the machine is busy.** On a slow or heavily loaded machine the prompt hook could end before it had saved the prompt, and the prompt was missing from the transcript. The hook now saves the prompt as soon as it starts and does not end before it is saved, within the editor's own time limit for the hook.
- **Saved conversations go to the right workspace.** When more than one editor on a machine was set up with ContextStream, the hooks could save a session's conversation with another editor's workspace, and sometimes its key, for example Codex's in a Claude Code session. The conversation was then refused and lost, or filed where your own searches could not find it. It is now saved with the same workspace, project and key the session's context uses.

## 1.0.177

- **A project `on` or setup makes for a folder is the folder's own, not a workspace hosted on ContextStream.** The API makes a project created with neither a repository nor a path a scratch workspace hosted on ContextStream, with ContextCode's edit mode on. `on --yes` and setup sent no path, so a plain folder's project became one. They now send the folder's path, and its repository's address when it has one.
  - Every way of making a project for a folder sends it: `on`, setup (`--yes`, `--project-name`, the picker and the wizard), `index`, and an ingest that makes the folder's project. `project(action="create")`, which names no folder, is unchanged.
  - A project made before 1.0.177 stays as it was.
- **A Windows folder's session is given its `init` call.** A linked folder whose path held a backslash, a quote or a newline got no `init` call with its workspace and project ids, so on Windows no session did. The path is now written escaped, as `"C:\\Users\\ada\\notes"`. A path with a backtick still gets no call.
- **The hosted server no longer says a folder's name matches no project while it lists one named like it.** When it cannot read the folder and finds no project for it, it now says the folder may belong to one of the projects it lists. With none listed, the text is as before.
- **The data-handling page lists what making a project for a folder sends:** the project's name, its workspace, the folder's absolute path (which can include your username), and the repository's address without credentials when the folder has one.

## 1.0.176

- **A folder `on` linked to a project it made works in Antigravity, Cursor, Cline and Roo Code.** A plain folder's project has no path and no repository, so a session whose connection cannot read the folder finds it only by its id. Claude Code and Codex were already given the ids.
  - Antigravity's start message and its reminders now give `init` the folder's workspace and project ids. Before, they named the folder alone, and `init` answered that no project was set.
  - Cursor's session start now reads the folder from the workspace Cursor names. Before, it read the folder its hook ran in, so a linked workspace got no `init` call with its ids.
  - Cline and Roo Code, which have no session start, get the same `init` call with each prompt in a linked folder.
  - A folder linked to no project gets the same text as before.
- **A machine set up before 1.0.175 gets its workspace without running setup again.** The first hook that needs it, in a folder where ContextStream is on, reads the ContextStream entries of Claude Code, Codex and Antigravity once. When they name one workspace, it is saved in `~/.contextstream/installation.json`, and sessions in folders linked to no project start with its context. Entries that name different workspaces, or none, change nothing. A hook never creates `installation.json` and never replaces a workspace saved there.

## 1.0.175

- **`contextstream-mcp on` makes the project it used to promise.**
  - In a folder none of your projects fits, `on` said a project would be created at the first session there. With Claude Code's default connection, and with Codex CLI and Antigravity through the relay, that session cannot read the folder, so none was made.
  - Now `on` makes it at once, as `setup --project-path` does: named after the folder, with its Git repository's address without credentials, and links the folder to it. In a terminal it asks "Create a project for <folder>?" (yes by default); `on --yes` makes it without asking.
  - The project goes in the workspace given with `--workspace-id`, else the one this machine's setup chose, else your only workspace. With several and none chosen, `on` asks which in a terminal, and otherwise prints the command for each.
  - Without a terminal or `--yes`, or when you answer no, `on` prints "It is not linked to a project yet." with the command that makes the project (`contextstream-mcp on <folder> --yes`) and the one that links an existing one. The command 1.0.174 printed to create one did not run.
  - `on` does not make a second project with the name of one already in the workspace: it prints the command that links the folder to it instead.
- **A session in a folder linked to no project starts with the context of your machine's workspace.** Before, it asked without a workspace, and decisions of another of your workspaces could reach the AI. Setup now also saves the workspace it gives your editors in `~/.contextstream/installation.json`; the hooks use it where the folder names none. A linked folder keeps its own. A machine set up before gets it the next time setup runs.
- **`off` says only what is true, and leaves no empty folder.** It names the project only in a folder linked to one; elsewhere it says "Nothing was deleted, and other machines are not affected." It removes a folder's `.contextstream/` when taking out the rules file `on` wrote there leaves it empty; one that holds anything else stays.
- **The setup wizard, run from a folder too broad to be a project, asks which workspace this machine uses.** After "None yet", with several workspaces it asks "Which workspace should this machine use?"; before, it chose none and your editors' entries carried no workspace. Since 1.0.174 this also happened in Downloads, Desktop, Documents and a temporary folder itself.

## 1.0.174

- **ContextStream can be on only in your projects, and you can turn it off or on in one folder.**
  - Two settings: `everywhere` (on in every folder, as before) and `projects` (on in folders linked to one of your projects, and in folders you turn on). A machine uses its own choice, else your account's choice, else everywhere.
  - The first setup on a machine asks where ContextStream should be on, with your account's choice selected, else only in your projects; picking your account's choice makes the machine follow it. `setup --active everywhere|projects|account` answers without asking; `setup --yes` alone follows your account's choice, else saves only in your projects. A machine set up before is not asked, stays on everywhere, and is told once how to switch.
  - `contextstream-mcp configure --active everywhere|projects` sets this machine's own choice and prints the command that undoes it: the previous setting, or `configure --active account` on a machine that had none; `configure --active account` makes it follow your account's choice again. `configure --offers off|on` stops or restores the one-time message in folders that look like projects.
  - When the setting becomes `projects`, in setup or with `configure --active`, the machine reads your projects at once, so the first session in a checkout of one of them links it.
  - `contextstream-mcp where [<folder>] [--json]` says whether ContextStream is on in a folder, why, and the command that changes it; `doctor` shows it too. `off [<folder>|'<pattern>']` and `on [<folder>|'<pattern>'] [--project-id <UUID>]` change this machine's list and print the command that undoes them.
  - `on --project-id <UUID>` keeps the link you chose: the background link check leaves it. When the project tracks another repository, it warns, and names your project that tracks the folder's repository with the command that links the folder to it. `link --project-id` warns the same way, and keeps its link only with `--pin`.
  - The home folder, the folders that hold it, a temporary folder itself, and Downloads, Desktop and Documents themselves are too broad to be a project. `on` never links them, and refuses `--project-id` there. Under `projects` it does not turn them on; under `everywhere` it says they are on. `on` there still takes out the entry `off` wrote, so the Undo line of `off` works and exits 0. `off` in the home folder or a folder that holds it covers that folder alone, and says so.
  - `off` takes ContextStream's rules out of a folder's own rules files and keeps a copy; `on` puts each back byte for byte, so `git status` is as before. A file Git tracks, a file Git cannot answer for, and a file changed after `off` are left as they are, each named with the reason.
  - In a folder where it is off, ContextStream adds nothing when a session starts there, its hooks capture nothing, it sends nothing on its own, and no project is created. The global rules of Claude Code, Qwen Code, GitHub Copilot CLI and Factory Droid still load there, with a first line that tells the AI to ignore them. In some editors the AI can still call ContextStream's tools; see `docs/clients.md`. Nothing is deleted, and other machines are not affected.
  - Under `projects`, the first session in a checkout of one of your projects links it and turns it on: at once in Claude Code, from the next session in Codex CLI and Gemini CLI. A folder that looks like a project but matches none is told once how to turn it on. Nothing in the system's temporary folders, no folder with a generated name and no checkout an agent made for its own work gets either; nor do the home folder and the folders that hold it, the temporary folders themselves (and those `TMPDIR`, `TMP` and `TEMP` name), Downloads, Desktop, Documents, or folders with generic names.
  - What decides, in order: `CONTEXTSTREAM_ACTIVE`, then a checkout's `.contextstream/config.json` with `"active": false`, then this machine's list in `~/.contextstream/active.json`, then a verified link, then the setting.
  - Codex CLI and Antigravity connect through `contextstream-mcp relay` while this machine uses off by folder; the relay sends `on`, never a path. Claude Code's header helper sends `x-contextstream-active`: `off`, `on`, or `default` where ContextStream is on only because no setting was chosen. It decides for the session's folder: when Claude Code runs it in Claude Code's config folder, it reads the session's folder from the Claude Code process (Linux, macOS), else from the record the session's start left.
  - On Windows the header helper cannot find the session's folder, so it sends `default`: ContextStream's tools are listed in every folder, and in an off folder the tool-call hook refuses each call. This was not tested on Windows.
  - New local files in `~/.contextstream`, none holding a key, each readable by you alone: `active.json`, `active-audit.json`, `active-account.json`, `active-account-state.json`, `active-offer-told`, `known-projects.json`, `first-sessions.json`, `rules-turned-off.json`, `rules-held-back.json`, and the files in the folders `quiet-sessions/`, `linking/`, `session-folders/`, `connection-answers/` and `connected-off/`. Folder paths in `first-sessions.json` and session ids in `quiet-sessions/` are kept only as SHA-256 digests. `session-folders/`, `connection-answers/` and `connected-off/` hold folder paths in full, in files named by digests. A file untouched for a week is removed when another is made; those in the last two are also removed when the Claude Code process ends. See `docs/data-handling.md`.
  - The account's choice is read from `GET /api/v1/users/me/active`.
- **Hosted type checks of a Next.js project now carry `next-env.d.ts` and the framework's generated types when Git ignores them, so the service checks exactly what your checkout has; when it can't, the check runs locally and says why.**

## 1.0.173

- **An old ContextStream API key left in an editor config or a project's `.mcp.json` no longer blocks ContextStream.**
  - Saving a new key replaces the old one in the editor configs setup wrote.
  - Claude Code's header helper sends the saved key under the same header name, so it wins over a static header; a helper that fails leaves the static header in place.
  - Only keys the API refuses are replaced. A refused key in a Git-tracked project file gets a personal local-scope override with the current key; the tracked file itself is never edited.
  - Another account's working key is left alone, and you are told once. New doctor findings: `other_account_api_key`, `unchecked_api_key`, `saved_api_key_refused`.

## 1.0.172

- The hosted gateway uses a new sign-in's access token when a request also carries an old API key header, so signing in again works even when an editor config still holds a revoked key.

## 1.0.171

- **Auto search in a project now uses ContextStream's server-side auto search in a single request and keeps its ranking, so the best-matching files come first.**
  - It applies to the first page of an auto search scoped to a project, without memory results. Explicit modes, later pages and memory searches are unchanged.
  - If the server's auto search times out or the route is not available, the search falls back once to the previous client-side routing; refusals and invalid queries are reported as before.
  - Set `CONTEXTSTREAM_SEARCH_AUTO_ROUTE=client` to restore the previous client-side routing. For the hosted HTTP server, set it on the gateway.

## 1.0.170

- **Find Decision Tables and saved questions by asking for a rubric in a skill. Preview the columns before starting a run.** A search of the tool catalogue for "decision tables", or for using a saved question as a rubric in a skill, now leads to the `questions` tool, whose title and description name Decision Tables first.
  - `questions(action="tables")` lists the workspace's Decision Tables; `list` lists its saved questions. A table holds the rows and a question defines the fixed answers. Listing a table never starts a run.
  - The answer of `tables` no longer gives a ready `run` call. It points to `list` for an active question and to `describe` with `source: {kind: "table", table_id}`, which previews how the table's columns map to the question before anything is scored, and it says that a new run spends credits and needs the person's confirmation. `limit` and `archived` apply to `tables` as they do to `list`.
  - When a workspace has no table, the answer says where to make one and that a skill can also use rows directly with a saved question. When it has no saved question, the answer points to the starter templates and says nothing has been scored.
  - Nothing changes in who is offered the tool: it is listed for the same workspaces as before, and only after a workspace is chosen.

## 1.0.169

- **A remote check you have run before can go straight to the hosted runner on a session grant, without asking the API.** Until now every hosted check asked the API for a one-call token, and the runner asked the API again before it ran the call. With a session grant the API answers once for a session, and the runner checks the grant by itself.
  - `contextstream-mcp run` (which Claude Code's managed Bash hook uses for every remote check) and the local MCP server's `check` tool both use it. A check goes on a session when two things are on hand: the grant of the workspace the check is made in, and what the API made of the same call before (the same caller, command and arguments, workspace, folder and checkout). Otherwise it runs as before, with a token and a connection of its own, and what the API makes of the call is kept for 15 minutes.
  - A grant is for one caller, one ContextStream workspace and one repository. A check in another workspace never runs on it, and the API's "no grant" for one workspace says nothing of another.
  - Both are kept on disk in `~/.contextstream/session-grants/`, so that a later `run`, which is a process of its own, finds them. A file is written beside its place and renamed into it, so several `run` processes can read and write at once. Files nothing has written for an hour are cleared. `docs/data-handling.md` says what each file holds and which of it is sent to the runner.
  - Nothing in that folder is trusted for being there. On Linux and macOS the folder must be yours and yours alone (0700); one that anybody else could reach is closed to them and emptied before anything is written to it, and one that is a link or another user's is not used. A file is read only if it is a plain file, yours alone (0600) and at most 64 KiB; a link, a folder or a pipe in its place is not read. On Windows the owner and the permissions are neither set nor checked: the folder and its files have the permissions your user profile gives them, and the folder is not narrowed or emptied; the plain-file and size limits apply there too. A grant with more than 10 minutes left is not one the API issued and is not used, and a grant is used only at the service the API named for the call's own stream (same scheme, host and port). A missing or damaged file counts as nothing kept.
  - A repeated `run` with both on disk and a minute or more left of the grant opens one session with the grant (never your API key), sends the command as one stream, ends the session with a closing frame, and makes no request to the API. With under a minute left `run` does not use the grant. The MCP server keeps its session for the workspace's later checks, closes it after 50 seconds without one, and uses a grant down to its last 5 seconds, asking for a new one behind the call when under a minute is left. A session is given 3 seconds to open.
  - The API is never asked for a grant in front of a check. It is asked beside a check that runs as before (`POST /api/v1/mcp/hosted-tools/grant`), on a task the check does not wait for, and only when no usable grant is on hand, the API has not said that there is none, and you are not out of credit. A `run` that ends before the answer comes keeps nothing, and the next one asks again.
  - Session grants are off for every account until the API enables them. It answers 403; that is kept on disk for 10 minutes, and no process asks again meanwhile. An API that does not know the route (404, 405) or does not take the workspace (400) is treated the same way. A refusal for credit or for too many calls, or a failure, is kept for 1 minute.
  - A check that went on a session is made again, once and as before, only when the runner itself says it ran nothing: it closed the session because the grant is over (close code 4002) or refused (1008), or it refused the call outright (a result that did not run, with exit 2). The same holds when the session did not open, or closed before the call was sent on it. After 4002 the grant is dropped and a new one is asked for beside the call; a call is never held up for one.
  - When a session closes in any other way after the call was sent on it, the call may have run and is not sent again. It ends as a check ends when its own connection closes that way: the MCP tool says the check was not run and how the stream ended, and `run` runs the command here if nothing had been shown, or ends with exit status 1 and `contextstream: the remote run ended without a result (...)` if output had begun. Output that began is never followed by a second run of the command.
  - After a session that was refused, did not open, or closed in any way but 4002, the workspace's checks run as before for 10 minutes, in every process.
  - The runner's refusal for too many calls a minute comes back as the call's own result (not run, exit 75).
  - What a check shows and returns is what the same check shows and returns with a token, with one difference: a failing check that ran on a session comes back as the runner made it, without the failure context the API adds from the call's record, and the API is not asked for it.
  - `run --tests-here`, speculative checks, `:prepare`, checks that belong to a verification trace and the hosted MCP connection do not use a session.
  - `CONTEXTSTREAM_SESSION_GRANT=off` turns it off for `run` and for the MCP server: no grant is asked for, nothing is kept in `~/.contextstream/session-grants/`, and every check has a token and a connection of its own.
- **Connections to the hosted runner are opened with one HTTP client per process, not a new one for each call.** `contextstream-mcp run` and the MCP `check` tool both use it. With `CONTEXTSTREAM_SESSION_GRANT=off` each call builds its own, as before.

## 1.0.168

- **Your message after a break starts waking the checkout's MachineStream machine, so the agent's first remote check no longer waits for it to resume.** The machine pauses after 15 minutes without a call, and the first call after that waited about 4.5 s for it. Until now only the session start (and an edit to a dependency manifest) sent the free background `:prepare` that wakes it, so coming back to a session that was already open paid the wait.
  - The prompt hook starts the same detached `:prepare` worker when all of these hold:
    - the message is a person's: a harness notification (a background task's report) or an empty turn wakes nothing;
    - the hosted runner ran one of the checkout's commands in the last 7 days (`~/.contextstream/check-times.json`, which counts a timing as evidence for a week): a checkout that never used MachineStream, or stopped, is left alone;
    - nothing used the machine in the last 10 minutes: no hosted run ended and no `:prepare` succeeded there (from any hook);
    - a hosted run ended after the last wake a message started.
  - So a chat with no remote check in it wakes the machine once, however long it runs, and an unattended session (`/loop`) cannot keep a machine awake with messages alone. At most, each hosted run is followed by one wake from a message (two after the clock is set back, below), which keeps the machine up to 15 minutes longer if no check follows it.
  - 10 minutes leaves 5 before the machine would pause for the agent's first command, and matches how long a successful `:prepare` keeps its checkout from being prepared again, so a worker a message starts is never turned away by the last successful one.
  - The hook's answer is unchanged, byte for byte, and is never later than it would be without the wake (beyond scheduling noise). The trigger reads two stamps, the check timings and the settings on a thread of its own, which the hook starts just before its context request and never waits for: those local reads start with the context request (typically 20 to 50 ms) and can run past the answer. When the hook's answer is ready it answers at once. If the reads have not finished by the time the hook ends (a disk that stalls them), that message's wake is skipped. On a file system that holds a read or write in the kernel, such as some FUSE mounts, the hook's process, though not its answer, can stay until it returns. A prompt without credentials wakes nothing. The trigger starts nothing outside a Git checkout.
  - The wake is recorded before its worker starts. If the worker cannot be started, or the hook ends between the two, no `:prepare` was sent and no later message wakes the machine until the next hosted run: the agent's first remote check then waits for the machine to resume, as before this change. Messages never repeat a wake that was recorded; a wake skipped before it was recorded is tried again by the next message that meets the conditions. Two messages at the same moment (two sessions in one checkout) can both pass the conditions and start two workers; only one of them sends `:prepare`, because `:prepare` keeps one call per checkout in flight, and the other ends without sending anything. A worker is given the message's folder when it starts and prepares that checkout only.
  - What is sent is what `:prepare` already sent, more often: a wake from a message can upload a snapshot of the checkout with your current changes at a moment when none was uploaded before (a message after a break, not only a session's start, a dependency-manifest edit or a check). Messages cause at most one such upload per hosted run of the checkout, or two for a hosted run from before the computer's clock was set back by more than 10 minutes (a wake stamped that far ahead is forgotten, so that a clock that was once ahead cannot hold off wakes until it catches up). The stamps and the check timings the trigger reads never leave your machine.
  - It follows the session-start trigger's switches: `CONTEXTSTREAM_SESSION_INIT_ENABLED=false`, or `CONTEXTSTREAM_HOSTED_TOOLS=off` (or `CONTEXTSTREAM_REMOTE_CHECKS=off`), turns it off, as does `CONTEXTSTREAM_REMINDER_ENABLED=false` (the prompt hook itself) and `CONTEXTSTREAM_HOOK_ENABLED=off`. Missing credentials or a catalog without `check` start and write nothing, and a stamp that cannot be written, or whose file system does not keep the time written, starts no worker. It runs wherever the managed prompt hook (`user-prompt-submit`) runs.
  - The trigger's stamps live in `~/.contextstream/prewarm/` and are readable by you alone (0600). When the trigger writes one, it makes that folder readable by you alone too (0700); until then the folder keeps the permissions your umask gives it (often 0775), and `:prepare`'s own dedup stamps in it always do (often 0664). Stamps older than 7 days there are cleared, `:prepare`'s own dedup stamps included.

## 1.0.167

- **Claude Code and Cursor: the tool-call hook's time limit now covers every call from the start, so a slow read no longer makes the editor report a timed-out hook.** In 1.0.165 and 1.0.166 the limit started only once the hook's own rules had decided, so a shell line, an MCP call, a file write or a Glob waited without it while the hook read its settings and state.
  - A call one of the hook's rules has not decided by the limit (because a file it reads, a git command it runs or a lock it waits for does not answer) gets as long again, up to 4.5 s after the hook started on Linux (3 s on macOS and Windows). If the rule still has not decided, the call is blocked with a reason: "ContextStream could not check … in time … The call did not run; run it again." The hook does not answer allow while a rule that could block the call has not decided.
  - What this costs: on Linux, a call whose read ends between 4.5 s and about 4.9 s after the hook started is blocked with "could not check … run it again", where 1.0.166 still gave the right answer just inside the editor's 5 s. On macOS and Windows the same is true from 3 s after the hook's program started (not measured there). A read that ends later than that got no answer from 1.0.166 and the editor ran the call; it is now blocked with the reason. On a healthy machine these reads take milliseconds.
  - The verification gate (push, PR, completion) reads your checkout with git for as long as that takes; the time limit covers only its two API calls. If the API has not been asked, or has not answered, by just before the hold ends (4.4 s on Linux, 2.9 s elsewhere), the call is blocked with "could not check this call against your workspace's verification gate". If the API fails, or does not answer within the gate's own 2.5 s, the call goes through, as in 1.0.166. The team-memory guard is held the same way: if its API has not answered by then, a team memory action is blocked with "could not check whether this account may use team memory"; if its API fails before then, the action goes through, as in 1.0.166.
  - Claude Code: a shell line waits for the remote-check routing only where setup marked the hook for remote checks (`--remote-checks` in the tool hook's command, written where a tool of your account left its command hints on this machine). `contextstream-mcp update` (or `update-hooks`) adds the mark to hooks an older setup wrote. Without the mark, a line is answered at the limit like any other call: if the routing's first reads end after the limit (3 s), the line runs here as typed instead of being handed to `contextstream-mcp run`. That is deliberate, so a stuck disk never holds every shell line.
  - The init gate decides from what it reads. Its hourly touch of the session's entry and the sweep of old prompt state are made after the answer is printed. Before, an hour-old entry whose touch could not be written (a full or read-only disk) let the MCP call through.
  - Run progress (opt-in) notes a tool call's start after the routing has decided, so its lock never holds a shell line.
  - A hook process now ends by 4.65 s after it started on Linux (it was 4.75 s), whatever it is still recording.
- **The tool-call hook's compliance events now reach the API, and the editor does not wait for them.** Before, each was dropped when the hook's process ended, so dashboards had no hook compliance rows. Once its answer is printed, the hook hands its events to a background process of their own (`contextstream-mcp hook compliance-send`), which sends them, and its own process ends at once.
- **After a downgrade, Claude Code can run the tool hook twice.** 1.0.166 and earlier do not know the tool hook marked for remote checks as their own: their `update-hooks` (which `update --allow-downgrade` runs) keeps it and adds their own beside it, and their doctor passes. Back on this version, doctor says that two tool hooks are set up and to run `contextstream-mcp update-hooks --scope global --editors claude`, which keeps one.

## 1.0.166

- **`contextstream-mcp run --tests-here <cargo test line>`: the tests are compiled remotely and their executables run on this machine.** The remote check service builds the tests and streams the test executables back; they run here, against this machine's own databases, services and files.
  - The stream is paced: the client says how many bytes it has taken and the service stays at most one window ahead. A call that comes back for a run it kept says again the last count it said, so a count lost with a cut connection is not waited for.
  - A take-back stream is written no further than the size the service named; a decoder that fails, a name sent twice or a folder that is not the run's own is refused. Each executable's sha256 is checked before it is kept. `docs/data-handling.md` says what is kept and where; `docs/clients.md` describes the option.
  - What the service says for you is shown once, as one plain line.
  - A line behind a local queue wrapper named in `CONTEXTSTREAM_QUEUE_WRAPPERS` runs here as typed; the wrappers are read past only to find the program the line needs, as `run` does.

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

## 1.0.164

- **The prompt hook answers within 3 s in Claude Code and Cursor, with what it had by then.**
  - Before, a slow API, another hook's lock or a busy disk could run past Claude Code's 5 s, which showed "UserPromptSubmit hook timed out".
  - What a deadline costs you: that prompt carries the context only if the API answered before the deadline, and nothing extra otherwise.
  - Guidance, notices, ContextAgents suggestions and the out-of-credits notice count as shown only once printed, so a cut prompt shows them again next time.
  - A prompt not yet sent to the transcript waits for the next hook.
  - `CONTEXTSTREAM_PROMPT_HOOK_BUDGET_MS` sets the deadline (500 to 4500; below about 1500 there is no time to fetch context).
  - Codex, Cline, Roo, Kilo, Windsurf and the clients with hook names of their own have no deadline, as before.
- **The Stop hook ends by 12 s in Claude Code (limit 15 s) and 7 s in Cursor (limit 10 s).**
  - A reply it has not sent to the transcript by then is sent by your next prompt.
  - That turn's Stop checkpoint is not saved.
  - `CONTEXTSTREAM_STOP_HOOK_BUDGET_MS` sets it, from 1000 up to the client's limit.
- **The out-of-credits notice is marked told only once an answer that shows it has been printed.**
  - A session start or prompt that could not print it tells it again next time.
  - A Cursor or Windsurf prompt, which cannot show it, no longer uses it up: Cursor tells it at the next session start.
- **The coaching turns and credit holds files are no longer synced to disk on each write.** A session removes its own leftover `*.tmp` copies older than an hour.

## 1.0.163

- **Hooks no longer force their state files to disk, so a busy disk no longer makes Claude Code report that a hook timed out.** Every prompt and tool call made a hook write several small state files under `~/.contextstream`, each with an fsync. On a disk busy with other work one such write could take seconds, and Claude Code showed `UserPromptSubmit hook ... timed out after 5s`. The files are still replaced whole (a copy is written and renamed over the old one), without the fsync, and reading the init gate no longer rewrites the shared state file on every tool call.
  - What this gives up: after a power cut or a crash of the machine, a session's live-run note or a transcript that was not sent yet can be lost. A state file such a crash left empty or cut short is treated as no state and written over.
- **The prompt hook and the tool-call poll now send the checkout's branch name, and the poll the tool's name, for the Agent Hub.** The branch is the one checked out in the session's working folder, read from `.git/HEAD` (no git process; nothing is sent for a detached HEAD). The poll also sends the name of the tool the session is about to use: its name only, never its input. Workspace members who can read the project see both in the Agent Hub.
  - To keep the branch name on your machine: `CONTEXTSTREAM_GIT_CAPTURE=off`, or `"git_capture": {"enabled": false}` in `.contextstream/config.json`. `CONTEXTSTREAM_MID_RUN_NOTICES=0` stops the poll, and with it the tool name.
  - A `HEAD` or `.git` file that is not a small regular file is never read, and a name with whitespace or control characters, or longer than 200 bytes for a branch and 120 for a tool, is not sent.

## 1.0.162

- **The setup wizard's Remote checks step says what you get, one recorded number, the price and where to change it.** The step now reads "Your agent's builds, tests and type checks run on a machine kept for your account, not on this one." Under it are one recorded run with its date ("Recorded December 5, 2026: four agents each ran cargo check on Ruff (49 crates) at the same time, with an edit of their own. The last finished in 13.78 s."), `Watch it run: https://contextstream.io/machinestream`, the price as the service gives it, your credits, and "Change it any time: contextstream-mcp remote-checks off, or Settings → Profile in the app." It no longer promises "a fraction of the time".
- **A wizard step's sentence wraps between words.** On an 80-column terminal a sentence longer than the card was cut in the middle of a word. Every step's sentence now wraps behind the gutter, and the Remote checks step fits 80 columns.
- **`contextstream-mcp remote-checks status` no longer calls remote checks free.** The price line ends "Exact repeats and checks that run on your machine are not charged." An account the service does not charge reads "Remote checks are included with this account." where it read "Remote checks are free for this account.", and an answer that carries no price reads "Remote checks use Context Credits by run time." instead of being read as a price of nothing.

## 1.0.161

- **`contextstream-mcp run` keeps trying to join a remote run whose stream broke, for as long as the service keeps it.** When the stream of a kept run broke, the client asked to join it again twice, at once and two seconds later. If the remote machine could not answer in those two seconds, as when it was busy swapping during a large build, the call ended with `the run could not be joined again`, while the run went on remotely with nobody to take its result. The client now asks at 0, 2, 5, 10, 15, 25, 35 and 45 seconds after the break, within the 50 seconds the service keeps a run, and stops at once when the service says it no longer has the run. When no try joins, the reason names the last answer and how many tries were made, for example `the worker answered 502 (8 tries in 45 s)`.
- **`contextstream-mcp run` keeps the remote result when the program the host lacks is missing here too.** The service reads a failed run's output for a program the host does not have and, when it finds one, says the failure was the host's, so the client ran the command again here. A test suite that runs a missing program on purpose (`bash: no-such-command-here-x: command not found`) therefore made a `cargo test` whose real failure was another test's run again here, on a machine without cargo, and end with 127 instead of the remote exit 101 and its failing test. When the named program is not on this machine's `PATH` either, the remote result and its exit now stand.

## 1.0.160

- **`contextstream-mcp run` says why the service declined a command, and no longer runs it here when its program is not installed here.**
  - A command whose shape the hosted runner refuses (exit 2) now says `the service declined to run it (<reason>)` with the service's own reason. It used to say only that the remote machine could not match this one.
  - A command the service did not run used to run on this machine even without its program. With no Rust toolchain here, `cargo test` ended in `cargo: command not found` (exit 127), which read as a broken build. Before running such a command here, the program of each step is looked up on `PATH`. Steps are split on `&&`, `||`, `;`, `&`, `|` and newlines; assignments, `env` and `timeout` are skipped. When a program is missing, nothing runs. One stderr line, `contextstream: not run: <why>`, says so, the receipt and the hook say the command ran nowhere, and the exit is 75, never a build or test result.
  - A line that cannot be read with confidence still runs here as before. That covers substitutions, subshells, groups, shell keywords, here-documents, an expansion in a program word, `BASH_ENV`, exported functions, and a step that sets its own `PATH` (`PATH=/opt/tools/bin cargo test`). Windows is unchanged.
- **Only a refusal about the command itself keeps it on this machine for a day.** Every refusal used to do that, including a busy workspace or a host with trouble of its own. Now only exit 2, or a refusal the service marks as caused by the command or the tree (`refused_class: "repo"`), is remembered. A busy workspace, no machine free, the host's own trouble, a broken stream or any other exit-75 answer is not remembered, so the next call, the hook's routing included, asks the service again. The hook's text says "for the next day" only when that is so.
- **A prompt is never lost from live run progress when another hook holds the session's lock.** When the prompt hook's bounded wait for the run-progress lock ran out, the prompt was dropped: the session did not show as working again, and runs waiting on it did not resume. The hook now leaves a marker beside the state file. The keep-alive or the next state update applies it under the lock.
  - A marker is claimed before it is applied, and the claim is kept until the state is written. A hook killed in between, such as by a Claude Code hook timeout, leaves the claim for the next update to apply.
  - Each marker has an id, and the session records the last one applied, so a claim applied twice changes nothing, even after `Stop` or the session's close. Markers without an id, written by earlier versions, still apply.
  - A marker written while the session's host is not known carries the host the prompt hook found. Applying it replaces the recorded host only when that host is no longer alive.
- **`serde_json` 1.0.157.** It fixes RUSTSEC-2026-0649: a `RawValue` read from a `Map` of untrusted data could hold more than one JSON value. 1.0.154 was locked before.

## 1.0.159

- **A project you may not open is answered like one that does not exist, and a write or a new project never lands somewhere else because of it.** MCP now takes the API's `404` "Project not found" for a project you may not open, the same answer the API gives for an id that names nothing. Every request says it takes that answer (`X-ContextStream-Accepts: project-not-found`); until the API sends it, a project you may not open answers `403` as before.
  - Only the API's own `404` for a route it lacks (`x-contextstream-error-code: ROUTE_NOT_FOUND`), or a `405` or `501`, means a sync-bridge endpoint is missing. A checkout whose project answers `404` no longer turns the bridge off for every checkout until the watcher restarts.
  - The watcher takes a project's `404` like a `403`: it pauses that checkout and warns instead of retrying.
  - A write naming a project the API answers `404` for is refused: nothing is written, and no other project is chosen for it. When the current folder is mapped to another project, the refusal names it, with the `project_id` to pass, and says to replace the stale id wherever it is set (`CONTEXTSTREAM_PROJECT_ID`, for one).
  - `init` naming a folder, session or project the API answers `404` for creates no project in its place and says so; pass `skip_project_creation: false` to have one created.

## 1.0.158

- **`capsule(action="review_credential")` says plainly why a connection signed in through OAuth cannot mint a reviewer credential.** ContextStream does not let a token issued to an app create credentials, and answers such a call with 403 (`app_token_not_allowed`); an API key still mints one. The tool answered with that HTTP error. It now answers that minting a reviewer credential needs an API key or your own ContextStream session, that nothing was created, and how to connect with an API key (`contextstream-mcp setup`, or the `X-ContextStream-API-Key` header on the hosted gateway), as a final answer with `status: "not_allowed"`. Any other refusal from the route, such as a restricted project, keeps the API's own message.

## 1.0.157

- **The Agent Coach Kit's upload errors never show a query left over from the upload link** (`coach.py` 0.5.1). An error's reason can hold the link with its query after it; the whole address is now taken out, not the link alone. A `Retry-After` below zero or not a number waits no time instead of failing the upload; above ten seconds it still waits ten.

## 1.0.156

- **The Agent Coach Kit for Codex Cloud uploads every file to `api.contextstream.io`** (`coach.py` 0.5.0). A file over 8 MiB went to a short-lived link on the storage service's own host, which `coach.py` printed and the environment had to allow. It now goes to a link on `api.contextstream.io`, in one request up to 64 MiB and in parts of 64 MiB above that, each part sent again on its own if it fails, read from the file one part at a time. The upload sends the kit's own User-Agent and never the API key, and follows no redirect. When the API answers a link on any other host, `coach.py` still uploads there and calls it only ContextStream's file storage, in errors too. No message shows the upload link, its token or an error page; a refusal shows only the upload service's own reason. A file can be up to 500 MiB, as before.

## 1.0.155

- **A `minimal`, `paths` or `count` search answer, and an exhaustive or refactor answer of lines, is its text alone.** Claude Code, VS Code and Codex hand the model the structured part of a result whenever there is one and drop the text, so the model read every row as JSON, with its keys, and the wire carried each row twice. These answers now go out without `structuredContent` on the hosted gateway, as stdio has always sent them: the text holds every row (a page cut for size, now with the whole size budget, says where the next one starts), the paging, the literal account and every caveat. A five-row `minimal` answer takes about half the bytes and a quarter fewer tokens to read; an exhaustive answer about a quarter fewer tokens. The search tool declares no output schema, so a result without a structured part is a complete MCP result.
  - Migration: `explain: true`, or `output_format: "full"`, brings back the full structured part, with every diagnostic, in every format. A program that reads `structuredContent` of a `minimal`, `paths`, `count`, exhaustive or refactor answer passes one of them.
  - The header of a `minimal`, `paths` or `count` answer names no query (the call holds it), and in an answer that is its text a routine switch from semantic to hybrid is said by the mode it names, not by a note.
  - An exhaustive answer of lines says a routine literal account in one line, and says plainly whether it holds for this checkout as it is now: `the index is this checkout's HEAD, with no uncommitted changes` when its HEAD is the commit the index holds (the remote head the API says it holds now) and it has no uncommitted change; `the service confirmed it holds this checkout as synced` for a checkout the sync bridge keeps; otherwise why to check again: its uncommitted changes were not searched, its HEAD is not the indexed commit, or it is not known whether it matches. `All N line(s)` and `no file has it` (every file of the checkout) are said only when the API also says nothing lies outside the index (`literal_match.nothing_left_out`); else the counts are of the indexed commit, and an answer that matches the checkout adds `Files outside the index were not counted and not searched.` unless a line already names what lies outside it. For a checkout the service keeps synced, uncommitted changes "may not have been searched". A session with no checkout gets no such clause. A miss is one line in the same words.
- **The literal account says what the index leaves out on purpose.** "Every committed indexed file was checked, like `git grep -F -n`" said nothing of tracked files an ignore rule keeps out of the index (`.ignore`, `.contextignore`, `.p4ignore`, the project's ignore file, folders it never indexes), which `git grep` reads. A scan of the whole checkout now counts the ones it would otherwise have indexed and sends the count with its batches (`x-contextstream-ingest-scan-ignored`); an API that keeps it ends the account with one line such as `297 tracked files left out by ignore rules were not indexed and not searched.`, shown after the counts in the one-line account.
- **Rows with their code carry no routine keys.** The default answer keeps its structured part (it holds more of each row's code than the text's preview), without the query and the time taken (the text's first line says both), a row's `literal_match: "none"` when no row of the page holds the words, score digits past the fourth, the part of a breadcrumb that repeats the row's path (`fn addDefaultHeaders`, not `services > webhook > deliver.go > fn addDefaultHeaders`) and the structured budget's report when it left no row out. On recorded agent sessions' answers this is about a tenth fewer tokens.
- **A setting gives later rows a preview of their code.** `CONTEXTSTREAM_SEARCH_FULL_CODE_ROWS=5` on the gateway, or `X-ContextStream-Search-Full-Code-Rows: 5` per connection, gives each row past the fifth of a compact answer the preview the text shows (its first four lines, at most 300 characters) instead of all the code the answer holds for it. Every row keeps its place. Off by default; `0` turns it off for a connection; the complete answer is never cut. On recorded agent sessions' answers with rows of code, 5 cuts the tokens by about 40%.
- **A row's identical copies are said after its code.** The text printed "identical chunk also in N other files" right under the row's place, where its code starts; it is now the row's last line, or on its place line when the row shows no code.

## 1.0.154

- **A server's own auto-update never refuses a latest release older than its binary** (a release taken back, or a release folder that holds an older one). It installs nothing and succeeds, so the server no longer keeps a refusal for a day or shows `--allow-downgrade` advice in its notice.
- **`--allow-downgrade` needs `--force`.** `contextstream-mcp update --allow-downgrade` alone is a usage error (status 2); before, it printed that it would install the older release and then said it was already up to date.
- **An HTML error page from the network edge is summarized as `edge error <code>: <reason> (<host>)`**, with its ray id. The summary no longer names the provider whose page it is.
- **The opt-in exhaustive rule also takes a hosted checkout that the service holds as synced as final.** With `CONTEXTSTREAM_EXHAUSTIVE_RULE=on` (or `CONTEXTSTREAM_TOOLSET=lean`), the session-start text says that an exhaustive search answer that says "the index is this checkout's HEAD, with no uncommitted changes" is final for the text it searched, so the agent does not run `git grep` for it again. A hosted server cannot see a checkout's uncommitted changes, so for a checkout a sync bridge keeps, its answer says "the service confirmed it holds this checkout as synced" instead. The rule now takes either as final. After a synced answer it still has the agent check locally any file changed in the session, which the sync may not hold yet, and, as before, it checks locally when the answer says some files were not indexed or not searched, or says neither. Search answers do not carry these words yet, so until they do the rule ends no check.
- **A media extraction summary shows the API's profile as `profile=`, and archive search names its stage `archive`.** Both named a cloud provider. Nothing in this repository names one now, except where a user's own credentials or code, a dependency or a value the API sends needs the name; a test reads every tracked file and lists each exception with its reason.

These changes shipped in 1.0.153 and were left out of its notes.

- **Claude Code sessions carry less ContextStream text in every model call.** Claude Code sends the rules in `~/.claude/CLAUDE.md`, the project's `.claude/rules/contextstream.md`, the four tool definitions it loads from the start and the session-start text with every model call of a session. Together these are about 740 o200k tokens smaller per call, plus what the session-start sections no longer carry:
  - The rules block says each rule once: about 450 tokens fewer (2,111 to about 1,665). The six-step workflow states the search, scope, saving and handoff rules, and the working rules add only what it does not say. They still say to check ContextStream before asking a clarifying question, that a turn that only lists or reads ContextStream items may skip `context` when nothing changed since the last grounding, and that plans never go to TodoWrite, a `plan.md` or `event_type="plan"`. The project header says where the rules are in one sentence (about 30 tokens fewer). `contextstream-mcp update-rules --scope=all` installs both.
  - `init`, `context` and `search` give the arguments an agent hardly ever passes by name and type only: `allow_no_workspace`, `client_name`, `auto_index`, `auto_update` and `account_mode` on `init`; `grounding_handle`, `format`, `tokenizer`, `distill`, `session_tokens`, `context_threshold`, `client_name`, `assistant_message` and `account_mode` on `context`; `tokenizer`, `explain`, `content_max_chars`, `exact_match_boost` and `include_vcs` on `search`. `search`'s `mode` description names only the modes that change an agent's choice; `hybrid`, `team` and `crawl` are still accepted. Every argument is accepted and read as before, and `help(action="reference", topic="init")` (or `"context"`, `"search"`) says what each one does. The four definitions are about 265 tokens smaller together; their budgets are now `context` 320, `init` 380 and `search` 600 o200k tokens.
  - The session-start sections are asked for the folder's project when its `.contextstream/config.json` names one: that project's lessons, decisions, plans and tasks, and those marked for the whole workspace. Before, the hook asked for the workspace alone and was given every project's plans, tasks and decisions and no lessons; in one measured workspace that was about 350 tokens of other projects' items in every call.
- **Every hook reads the session's workspace and project as one scope.** Each id comes from `CONTEXTSTREAM_WORKSPACE_ID` or `CONTEXTSTREAM_PROJECT_ID` when it is set, otherwise both come from the nearest `.contextstream/config.json` (up to eight folders up) that names either. A folder's project counts only with its own workspace, the same workspace id written in another letter case included. Session start, the prompt hook, and the post-compact, subagent and transcript hooks read the same ids. A folder whose config names only a workspace (or an id that is not one) takes no parent folder's project, neither from a parent's config nor from a parent's entry in `~/.contextstream/mappings.json`; its own entry there still counts. A folder with no config of its own works in its parent's scope, as before.
- **Three opt-in settings, all off unless you turn them on:**
  - **The exhaustive rule.** `CONTEXTSTREAM_EXHAUSTIVE_RULE=on` (or `CONTEXTSTREAM_TOOLSET=lean`) adds one sentence to the session-start text: an exhaustive search answer that says "the index is this checkout's HEAD, with no uncommitted changes" is final for that text, so the agent does not run `git grep` for it again, unless the same answer says some files are not indexed or were not searched (files over 5 MiB, tracked files left out by ignore rules); any other answer is checked locally. The session-start hook reads the setting, so set it where your editor's hooks see it: a setting in an MCP config's `env` block reaches the server, not the hooks. Search answers in this release do not say those words yet, so for now the rule ends no check.
  - **The lean toolset.** `CONTEXTSTREAM_TOOLSET=lean` for a local server, or the header `X-ContextStream-Toolset: lean` for the hosted one, lists 21 tools where the complete toolset lists 43: `init`, `context`, `search`, `session_capture`, `session_capture_lesson`, `capture_plan`, `memory_read`, `session_read`, `memory`, `session`, `entity`, `capsule`, `progress`, `graph`, `graph_read`, `project`, `project_read`, `coordination`, `skill`, `help` and `delete`. A client that names every tool it does not load in each model call, as Claude Code does, then names 17 instead of 39. The default toolset is unchanged.
  - **Init with the first message: a prototype; keep it off for now.** With `CONTEXTSTREAM_HOOK_INIT=on` where both the hooks and the MCP server read it, on macOS and Linux, the local stdio server of a Claude Code session listens on a socket in `~/.contextstream/run` that only you can reach. For the session's first message the prompt hook asks it to run `init` with the message, never indexing, updating or creating a project, and opens its text with a `[CONTEXTSTREAM INIT]` note (the session, workspace and project ids, the resume hint and what the answer gives to act on), so the model does not write the call. It is still being measured. With no local server for the session (a hosted server, or after `/clear`, which gives the hooks a new session id) the first prompt waits up to 250 ms for the socket and the model calls `init` as before; an `init` that takes longer than 2.5 seconds is also left to the model.
- **Search lists a memory row where the API ranked it, and a transcript search for a question shows the passages that answer it.** With `include_memory`, the text listed every memory row after the code rows, so a memory row the API ranked third was numbered last on a full page. Rows now keep the API's order; a memory row is labelled `[memory]` or `[node]` and shown without a score, since memory scores are on their own scale. The structured rows are unchanged. `memory(action="search_transcripts")` showed a message only when it held the whole query, which a question never does. For a query that no message holds word for word, a match now shows the passages that hold the query's parts (its quoted phrases word for word, its other words by their stems): in each message the passage that holds the most parts and one more where it adds parts, at most three passages of up to 280 characters per match, in the conversation's order.
- **A related project's section no longer carries the note on which name a callers question was searched for.** When the code graph cannot answer a "who calls X" question, the keyword search for X's name runs in the related projects too, and each related project's section printed the note on the name beside its rows, where it read as that project's fallback. The note is now said once, above the session's own rows; a related project that did answer from a fallback still says so. The search reference (`help(action="reference", topic="search")`) now also says what becomes of a callers question the graph cannot answer: it is searched in keyword mode for the name it asks about, the answer says so above its rows, and when no line holds the name the question is searched by meaning.

## 1.0.153

- **A callers question about a function written as code is searched in keyword mode, for the name it asks about.** In auto mode, "who calls X", "what calls X", "callers of X", "find callers of X", "where is X called (from)" and "where do we call X", with X written as code (the questions the code graph answers), went to hybrid whenever the graph did not answer them: when it could not serve or had no answer. They now go to keyword, which ranks the lines that hold the name, and the keyword search looks for the name itself (the function's own name, also out of a graph id such as `svc/server.go::handle` or a member such as `Repo.Save`), not the question as written, which no line holds, in the session's related projects too: the answer says above its rows which name it searched, and no longer opens with "No indexed file contains this text" and a low-confidence line. When the name is in no line, the question is searched by meaning, as before. On the recorded keyword answers of a search benchmark on go-gitea (searched as written), the first caller of `CheckPullMergeable` moved from second to first and `SanitizeRefPattern`'s first caller from off the page to second against hybrid; no other of its eight callers questions moved. A search asked for keyword mode by name searches the text as written, and questions in words, about a file or a name in capitals, and about what a change breaks keep their modes.
- **CI jobs and scripts should run plain `contextstream-mcp update`.** Without a terminal, `contextstream-mcp update --force` is taken for the auto-update of a server up to 1.0.151 (see below): it then reinstalls nothing and can exit with status 4. Plain `update` installs a newer release and succeeds, and says "Already up to date" otherwise.
- **A release mirror's binaries are checked against the release's own checksums, and a mirror does not pick the release.** With an `https://` mirror in `CONTEXTSTREAM_RELEASE_BASE_URL`, `update` reads the binary from the mirror but the latest version (`version.json`) and `checksums.txt` from the release bucket. Only `https://` addresses and absolute `file:///` folders are taken; anything else is ignored.
- **`update --force` no longer installs a release older than the binary** (a release taken back, say) unless `--allow-downgrade` is passed; it says so and exits with status 3.
- **A refused auto-update is remembered for the binary that was refused**, not for every copy of its version: another copy, in a folder of its own, still updates.
- **A server's own auto-update downloads nothing when the binary on disk is already the latest release** (the server restarted, or another process updated its copy); it succeeds, and the server restarts into it.
- **A forced run rebuilds files whose content has not changed, and never replaces a newer copy.** A forced ingest sent every file, but no batch said it was forced, so the server skipped each file it already held with the same content, and a forced re-ingest could not repair the index of an unchanged file. Each content batch of a forced run now asks for that, as `rebuild_unchanged`: `contextstream-mcp ingest --force`, and `project(action="ingest_local"|"index", force=true)` both locally and through the hosted MCP, whose sync bridge sends it for the refresh you asked for. A server that supports it rebuilds those files and charges each as a changed file, within the account's credits; it still keeps a newer copy of a file that another machine wrote, and the workspace's branch policy, so a forced run from a checkout at an older commit does not overwrite other machines' work. A server from before it ignores the field: there a forced run skips unchanged files as before, and overwrites nothing. The batch never says `force`, which such a server applied past its version guard. An ordinary run still sends only new or changed files and asks for no rebuild. A sync bridge's first refresh of a checkout, and the full local re-scan a run starts after an interrupted earlier one, still send every file but let the server skip what it already has. `ingest --force --help` and the tool's `force` description say so.
- **`doctor --repair` clears the "readiness local evidence is stale" failure it suggests repairing, and an older project rules file no longer brings it back.** The check failed on any stale readiness record, and the repair rewrote the editor's MCP config and rules, which record fresh `configured` and `taught` evidence. What the editor itself recorded while it ran, above all the rules Claude Code last loaded, is recorded again only the next time it runs, so after an upgrade that changed the rules the check stayed red after the repair. The repair now also retires the records an editor made under an older teaching, config or rules version; that stage then reads as not yet observed until the editor records it again, as after a fresh setup. A session that loads a project's rules file an older release wrote (such as a project `CLAUDE.md`) no longer counts as readiness evidence, so it does not turn the check red again; run in that project, doctor's project rules check names the fix, `contextstream-mcp update-rules --scope project --editors <editor>`, which changes the project's files only when you run it. `doctor --repair --dry-run` lists what the repair would retire and changes nothing.
- **No log line holds a search query or a key made from one, and no line at info or above holds a local path.** The debug line written for each API request held the request's URL, with a GET's query string, and its whole body: a search's or recall's query, context's message, an ingest batch's file contents. It now holds the request's path without the query string and the body's size. The debug line written for each search, media search and media list held the query's text; it now holds the mode and the query's length. The debug lines for a cache hit of a search, a memory search, a transcripts search and a recall held the cache's key, a hash of the query and of fields that can be guessed; the warm cache's debug lines held its scope hash, which for recall, grounding, lessons and decisions holds a hash of the query. Neither is logged now. Lines at info, warn and error that named a local folder or file (the `project(action="ingest_local")` run, a session's automatic index, the index keeper, the file watcher, a search's repair of the local index, the link audit, the auto-update check and setup's warnings) now give the path's length, the project id, or a file name such as `settings.json`; a run in which the server refused files logs how many, not their names. The hosted gateway no longer logs a client's folder path at any level (it did at debug on every `init`). Some debug lines of a local server still name a local file or folder: the file watcher, the index keeper, a search's repair of the local index and its scope, the hooks' background index and git hooks setup, a checkout's config check, and the scan's notes on files it compacts, defers or skips. Debug logging is off unless you turn it on. Tests now fail when a log line takes a query's text, a key made from it, or a request's URL or body, at any level, or a path at info or above. They read names and methods, and a name a `let` binds to such a value; a value under another name can still pass them.

## 1.0.152

- **Upgrading a system-wide install.** A copy in a folder that belongs to root, such as an editor's `/usr/local/bin/contextstream-mcp`, stays on 1.0.151 until you update it, because the background auto-update never uses sudo. To update it, run this once in a terminal:

  ```sh
  curl -fsSL https://contextstream.io/scripts/mcp.sh | CONTEXTSTREAM_INSTALL_DIR=/usr/local/bin bash -s -- --sudo
  ```

  From 1.0.152 on, `contextstream-mcp update --sudo` does the same.
- **CI scripts should run plain `contextstream-mcp update`.** Without `--sudo` it never uses sudo: it installs into the folder the running binary lives in, and when that folder belongs to root it installs nothing and exits with status 3.
- **A `minimal` or `paths` search answer is its places, and about a third smaller.** A five-row `minimal` answer was 1.5 to 2.9 KB and a `paths` answer with no row 0.9 to 1.5 KB, much of it notes that said nothing was wrong. On a project with no related projects or linked workspaces, five rows now take about 1.0 to 1.4 KB and a miss under 400 bytes. On a project with related projects and a linked workspace, whose notes on those sources stay, a miss takes about 0.6 to 0.8 KB and ten `minimal` rows about 2.3 KB. No row the API sends is left out, and each keeps its place.
  - A fallback is said only when it is one. The API reports the ordinary ways it makes an answer as fallbacks: the exact scan answered an identifier before the ranking (`postgres_identifier_hedge`), the text match ran because the ranking had no row (`postgres_ilike_fallback`), rows that hold the text were added from the literal scan (`literal_supplement`), and other ranking rules and filters. The compact answer (no `output_format`, `minimal`, `paths`, `count`) no longer prints `[FALLBACK]` or sends `fallback_used` and `fallback_reason` for these, in any format. The text match is routine on a miss only: the API gives the same reason when its ranking could not be read at all, so an answer whose rows came from the text match still says so. A fault (an index that could not answer, a timeout, a pattern that was not run) and any reason the tool does not know are said as before.
  - `minimal`, `paths` and `count` leave out the graph's `[GRAPH_SIGNALS]` alerts on the matched files, which are advice for reading the code; the default answer keeps them. (The API already sent none for `paths` and `count`, and now sends none for `minimal` unless the search asks with `explain: true`, which the tool now sends to the API when its caller asks for the complete answer.)
  - In `minimal` and `paths` the structured answer has no `query` (the call holds it), and a miss is one line with no hint, such as `No results (keyword, 25 ms): no indexed file has it.` A `minimal` row's score has four significant digits (0.6675), which still tells neighbouring rows apart, rank-fusion scores such as 0.0163 and 0.0158 included.
  - In `minimal` and `paths`, a routine literal account (every indexed file checked for the whole query in its own case; the text found or proved absent; the API's routine wording and nothing else) is its counts: `literal_match` has `found`, `complete`, `lines` and `files`, and `not_searched` with the API's sentence about files over 5 MiB that are never indexed when there is one; the text says it in one line. An API that says so (`literal_match.routine`) decides which accounts are routine; for an older API the tool matches its sentences. Either way the cut keeps any sentence past the routine wording (such as a note on a trimmed query) beside the counts, and a statement in other wording is kept whole. An account that is not routine keeps its `statement`: an incomplete scan, a fragment of the query, a match that ignored case, a query that reads as a regex searched as text (the regex was not run), a regex scan, rows from files above the committed index generation.
  - In `minimal` and `paths` a related project's section lists its projects and rows without the closing hint and without the "bounded identifier lookup" advice of a search that ran in the mode it was asked in (another note is kept), and the related projects' rows that are not shown are counted in one note ("Also searched: 2 related projects (9 row(s) not shown)") instead of one per project.
  - "The service did not confirm it searched this checkout's uncommitted changes" is no longer said of a checkout that is the index's: no uncommitted change (a changed or new file) by its git status, read when the answer is made (a read at most 2 seconds old counts), and its HEAD the commit the API names as the one the index holds. Such a checkout gets no note and no `scope_reliability` in the compact answer. The note stays for any other checkout: one with a change, on another commit, or whose indexed commit the API does not name, one whose git status and HEAD do not come back within 300 ms, and wherever the tool cannot read the checkout (a hosted server, which never reads the caller's folder). In `minimal` and `paths`, `scope_reliability` carries only its `reason`; the text says the rest.
  - "1 result" instead of "1 results"; the note on rows of other sources that are not shown is shorter, and in `minimal` and `paths` it is only its hint (`explain: true lists the rows not shown.`).
  - Migration: `explain: true`, or `output_format: "full"`, returns the complete answer as before, with every fallback reason, the query, the literal statement, the graph's alerts and the whole `scope_reliability`, in every format the API sends them for. The default answer (no `output_format`) keeps the query, the alerts and the statement.
- **"What breaks if I change X" is answered from the code graph.** In auto mode, "what breaks if I change X" and its close phrasings ("what will, would, could or might break if I change, rename, remove or delete X", "what breaks when I change X", "if I change X, what breaks", "what depends on X", "impact of changing X", "what's affected by changing X", "the X function"), with X written as code as a "who calls X" question takes it, are answered from the code graph of the session's own project with the same usages request a "who calls X" question sends, under the same rules and the same 800 ms wait, and charged as that request is (an impact question does not run the graph's impact analysis): X's direct callers, functions and files that call it from their top level, each with its file and the line where it is defined, the matched definition with its place, and one line on what the walk did (one level; whether they have callers of their own is not checked). More rows than the limit are paged with `offset`. When the graph cannot answer (it holds no function of that name, it is being built or is older than the code index, the request failed or did not answer in time, the plan has no code graph (403; any other 403 is said to be a refused request), no credits are left or a payment is due (402), the name is not one the graph can be asked by or one more functions share than the graph lists, the answer does not say for sure), the ordinary search answers after one line that says why; a function nothing calls is said in one line before it. A name the graph answered is no function (such as a product or a setting written like code, `OpenSSL` or `max_retries`) is not asked again within the minute, for that caller and project, for a callers question either. The callers answer's structured half now names its `question` ("callers"), as the impact answer does ("impact", with `direct_callers_complete` true or false and the `walk`).
- **"Who calls X" is answered from the code graph for a session scoped by its connection headers.** A session that never called `init` and takes its workspace and project from the connection's headers (`X-ContextStream-Workspace-Id`, `X-ContextStream-Project-Id`), as agent harnesses and hosted calls that keep no session between requests do, was searched in that project, but the graph was never asked: the graph answered only for a project bound to the session, so these callers questions got the ranked rows of the ordinary search. The headers' project now counts as the session's own when nothing bound one (and no other workspace was bound), under the same rules as before: the request names no other project or workspace, and the scope step neither replaced nor corrected it. A callers question the graph is not asked now records why in the call's telemetry (`graph_outcome`: `request_shape`, `no_session_project`, `other_workspace`, `scope_corrected`, `local_twin`, `other_project`, `searched_elsewhere`, `checkout_project` or `cached`, with `graph_billed` 0) instead of nothing, also when its answer returns before the graph is considered: from the 30-second result cache (`cached`, or `request_shape` for a request the graph would not serve as asked), or in `guided` mode and in `fuzzy` and `vector` mode where those have an answer of their own (`request_shape`).
- **`contextstream-mcp update` installs where the running binary lives, uses sudo only when asked, and removes no other copy.** An update run from `~/.contextstream/bin` left the folder to the installer script, which wrote its default `/usr/local/bin` through sudo wherever sudo works (in a terminal, or with sudo that needs no password, as for the background auto-update on many servers). Before installing, the script removed every copy on the PATH under the home folder other than the one it was about to install, even when the install then failed. Afterwards the updater removed the copy the PATH ran when it was under the home folder and older, and the check after an auto-update removed it whatever its version. An update now:
  - downloads the release itself, as on Windows, checks its SHA-256 against the release's `checksums.txt`, and installs it into the folder the running binary lives in, `~/.contextstream/bin` included, or into `CONTEXTSTREAM_INSTALL_DIR` when that is set (it must be an absolute path). The new binary must run and report the version being installed before it replaces the old one, in one step;
  - uses sudo only when the folder belongs to root, this user cannot write to it, and `--sudo` was passed. That holds for a folder `CONTEXTSTREAM_INSTALL_DIR` names too: naming a root-owned folder there and passing `--sudo` installs into it through sudo. The release is checked as this user in a folder only this user can open, then copied into place by root. Otherwise the update installs nothing, says what to run (`contextstream-mcp update --sudo`, or `CONTEXTSTREAM_INSTALL_DIR=<home>/.local/bin contextstream-mcp update` for a copy of this user's own), and exits with status 3. `--sudo` does nothing on Windows, and says so;
  - never removes or changes a copy it did not install: it says which copy the PATH runs and lists every other copy on the PATH with the version it reports.
- **The background auto-update updates the binary that is running, and says when it cannot.** It ran whichever `contextstream-mcp` the PATH found. It now runs the running binary, so it updates that copy in its own folder, and the server's in-session restart runs the new file (on Linux it tried the replaced one, "<path> (deleted)", and failed). The auto-update never passes `--sudo`, so it does not update a copy in a folder that belongs to root. When an update refuses for that reason, the `init` that started it still says it started; the reason is kept in `~/.contextstream/auto-update-refusal.json` for a day, and from the next `init` on, in that process or a new one of the same version, the notice says the update was not installed, why, and the command to run, and the refused update is not run again. A failed auto-update logs the end of its output, where the reason is, not its first 200 characters.
- **`setup` and `update-hooks` no longer put an older binary in `~/.contextstream/bin`.** When the copy there reports a newer release than the binary running them, it is kept.
- **Servers up to 1.0.151 no longer lose their binary to their own auto-update.** Such a server runs `contextstream-mcp update --force` with no terminal, and when that succeeds it removes the copy its PATH runs if that copy is under the home folder and is not `/usr/local/bin/contextstream-mcp`, whatever its version: a copy of the user's own that comes first on the PATH was removed, and a binary in `/usr/local/bin` that the user cannot write was downloaded again, installed into `~/.local/bin` and removed on every auto-update. The first update to this release is made by the updater of the release you have, which runs the installer script from contextstream.io; that script is changed so that, in such a run, it keeps the install but reports a failure (exit 4, "restart your editor") when the server would remove the copy, and installs into `~/.contextstream/bin` rather than ahead of a copy that is not the user's. Once this release is first on the PATH, the server's next auto-update runs this release's `update --force`, which now knows an older server's run (it has no terminal, and this release's servers mark their own): it never downloads the release already installed, and it exits with status 4 and "restart your editor" instead of 0 when the copy the PATH runs would be removed. A server of this release marks its own auto-update and updates as above. An `update --force` run with no terminal by anything else (a script, say) is treated as an older server's. Updaters before 1.0.29 run the script without saying so and are not covered.
- `CONTEXTSTREAM_RELEASE_BASE_URL` names another release location for `update`, as it does for the installer script: an `https://` mirror, or a `file://` folder laid out like the release bucket.

## 1.0.151

- **A cached answer goes only to the person it was read for.** On the hosted gateway, `memory(action="list_events")` kept its first page in the regional warm cache under the workspace and project alone, and `graph_related` kept its answer under the workspace, project and node. Both answers hold what their caller may read, such as their own personal events and the events of the projects open to them, so the cache could give them to another member of the workspace asking the same within 30 seconds (2 minutes for `graph_related`). Every answer is now kept under its reader's own key, and not kept at all for a caller the gateway cannot name. That includes code-graph answers, which differ by reader too: the API takes the graph tier from each caller's plan, so a shared answer could reach a reader the API would refuse. `list_events` also keys its page by the type and limit asked for, so the list of every type is no longer answered with an earlier list of one type.
- **A cached code-graph answer is the answer to the same request only.** `graph(action="unused_code")` was kept without its `element_type`, `limit` and `offset`, `graph(action="circular_dependencies")` without its `limit` and `offset`, `graph(action="call_path")` without its `max_depth`, `source_type` and `target_type`, and `graph_impact` without its `element_name`, `change_type` and `target_type`, so a request could be given the cached answer to another. Each is now kept with every parameter that changes its answer.
- **A request with both an API key and a token is cached for the key.** The API is asked with the key, but the hosted gateway kept such a request's answers, and its access checks, for the token's subject, whose later requests with the token alone could be given them.

## 1.0.150

- **An index request that started no job says why.** When the API started no job, `project(action="index")` on the hosted gateway, and `projects_index`, answered only "Index job requires_repository_reconnect for project <id>." (or `requires_sync_bridge`). They now show what the API says to do, such as "Reconnect GitHub to refresh <repo> into the hosted index.", or the sync bridge's setup steps. A job the API started still names its status.
- **A failed call's telemetry names why the API refused it.** Every 400 the API answered was reported as a bare `http:400`. The API's common reasons now have fixed names: `http:400:repository_link`, `not_a_member`, `conflicting_arguments`, `invalid_value`, `missing_argument` and `schema_mismatch`. Only the name is sent, never the API's text, which can quote values. Anything else still reads `http:<status>`.

## 1.0.149

- **A busy machine no longer makes a scan send the checkout again, and searches wait reliably for edits on their way.** The hook, the CLI and the sync bridge share each checkout's local index files. One that found a file held by another gave up after about half a second, so a scan that had just sent files could leave them unrecorded, and the next scan sent them again (after a first index or a full rescan, the whole checkout). Background work (the keeper, a hook's worker, scans) now waits up to 10 seconds; an update that still cannot be written is kept for the next process, and a manifest that cannot be read is never written over. A scan whose manifest cannot be read for a disk error is put off instead of treating every file as new; a manifest that is damaged reads as empty, as before, so the next scan sends the checkout and writes a sound one. An update left for the manifest that cannot be read for the moment is kept until it can be, never deleted unapplied. Hooks and the search tool's preflight wait no longer than their own budget, off the hook's thread, so a held file or a slow git does not hold up the agent's tool call or the prompt's context; this includes an edit the edit hook sends itself when it cannot start its background sender. The repair a search starts for a checkout whose index is behind waits off the MCP server's async workers, so other tool calls answer meanwhile. A search keeps waiting, within its budget, for an edit's upload while another process holds the list of uploads on their way, and an upload that was cut off is released even then, instead of holding searches for up to five minutes. In background work, reads of a checkout's remote, HEAD and branch wait up to 5 seconds for git instead of 300 ms, so a slow git no longer loses a bound checkout's remote identity or makes it look like one with no commit. `contextstream-mcp run` watches for Ctrl-C before it opens a remote run's stream however late a busy host starts the thread that waits for it, as it does for a hang-up or a caller's timeout on Linux and macOS and for Ctrl-Break on Windows, so such a signal closes the run on the service.
- **The hook ahead of a ContextStream search ends within the time its client gives it.** It waited up to 4 seconds for an edit's upload on its way and then sent what was waiting for up to 1.5 seconds more, so with an upload on its way it could run 5.5 seconds, past the 5 seconds a client gives that hook. The wait and the sending now share one limit of 3 seconds; what is not sent by then waits for the next drain. Every hook also ends once it has answered: work it left behind gets a quarter of a second to finish what it is writing, and is not waited for after that. Most hooks that find the session's state for mid-run notices held by another process now wait for it a second at most, then show no notice that time and leave it for the next hook, instead of waiting for as long as the other process holds it; Codex's session-start and prompt hooks still wait as before.

## 1.0.148

- **Files an older release left out of a local index are sent after the upgrade.** Releases before 1.0.135 skipped tracked files that a Git ignore rule matches, such as a tracked `config/local/settings.example.ini` inside a folder that a `/config/*` rule excludes. An index those releases wrote less than 48 hours earlier still counted as up to date, so the scans that skip an up-to-date index (a session's first `init`, the hook that indexes for hosted MCP, `setup --yes`) did not run, and those files stayed out until the next scan of the whole checkout. A local index now records which file selection the complete scan that wrote it used. An index from an older selection, including every index written before this release, no longer counts as up to date, so the next of those scans catches it up: once, or once per page on a checkout larger than the scan's file cap, and again after a run that was deferred. It sends only new or changed files, here the files the older release left out; when nothing is new or changed, it sends no file. The selection is versioned again whenever a release starts sending files it used to skip.

## 1.0.147

- **A query that is a `::`-qualified name is searched as a symbol.** A name such as `Lock::lockKey`, `Session::saveDraft`, `Session::Save`, `Net::HTTP` or `tokio::spawn` (two or more parts, each an identifier), asked on its own (quoted or not, or after a file path as code-graph ids are written: `store/repo.go::SharedHelper`), was a symbol query only when a part held `_`. Now it is, unless it is written as a call (`Vec::new()`) or every part is hexadecimal, as in an IPv6 address (`fe80::a1b2`): hybrid takes its symbol pass (keyword first, then refactor), so the usages refactor finds are listed; rows that hold the name are ranked first; with no mode named, a keyword miss for a name in lower case (`tokio::spawn`) retries refactor and then exhaustive instead of hybrid (a name in mixed case or with `_` keeps keyword's bounded identifier search, as before); and the answer carries no project-map hint or graph context. A name inside a longer query, and a capital inside a word anywhere else, count as before: file paths, error messages, log lines, questions, quoted text and bare names (`getUserById`) are searched as before.

## 1.0.146

- **Exhaustive and refactor answers are line rows, as `git grep -n` prints them.** A line row is a place (`path:line`) and, once the tool has checked that it holds the match, its line: trimmed, or a window of 120 characters around the match of a longer line (wider only for a wider match); with `output_format: "full"` or `include_content: true` named, the whole line up to 600 characters (a longer line: the 600 characters around the match). The text and the structured row show the same text. An exhaustive search, or a refactor search you name of a bare identifier, that names no `output_format`, `limit` or content asks for 50 rows (unless `search_limit` is set to other than setup's 15).
  - The check: the literal text for exhaustive; for refactor the identifier at identifier boundaries in a written form the refactor search builds (`lock_key` for `lockKey`, not `lock.key`). A row whose line fails it, or whose line alone does not fit the answer, shows its place, and the first line counts those rows. An exhaustive query the API answers by pattern search, and a refactor of a name that is not bare, list places only. `minimal`, `paths` and `count` show no line. How many an answer holds is said from the answer alone, in every format: "in all" or "N matches" only when the answer states its total complete (the literal scan with a complete account, the refactor search's own lane with no lower-bound mark), "at least" when it marks a lower bound. A `paths` answer counts files, as does a refactor of a name that is not bare with no format named, which the API answers with its page's files; a refactor's also says how many usage lines there are. A pattern search (a one-token regex or glob), and a refactor request the API answers with a pattern or ranked search instead, return one page of rows not all checked against the query: every format says so (a ranked search's count is its count of candidates), and points to `mode: "exhaustive"` on the literal text for every line. A search that ran out of time before any row says so, and how to narrow it.
  - The rows, their order, the total, next offset and cursor are the index's in every format, however the answer came about (auto, a fallback from keyword or hybrid). A path is the index's own; where the format gives paths from the session's folder (none named, `minimal`, `paths`), the hosted server joins it to that folder, and a local session joins it to the searched project's checkout root (the nearest folder at or above the session's folder that holds a ContextStream config, within the same Git checkout, when `init` bound that folder to that project) only for a file inside that root. A row of another project keeps the index's path.
  - The tool's own scan of the checkout no longer adds rows to these answers, in any format (`paths` and `count` too) or fallback, and an exhaustive or refactor search with no index hit no longer falls back to scanning the checkout.
  - For new or uncommitted files the index does not hold yet, run `project(action="ingest_local")` and search again, or read those files directly.
  - When a keyword answer says which text it matched, a row the API built as one matching line shows the part of the line around that text, and its structured `content` only when the line holds it; an answer that does not say keeps its rows as before.

## 1.0.145

- **`init` answers with what the next calls use; `detail="full"` initializes again and returns everything.** An `init` answer stays in the conversation for every later model call. For a small project it was about 7,150 bytes of structured content (about 1,690 o200k tokens) and 2,862 bytes of text (about 581); by default it is now about 1,900 bytes (about 540) and 1,800 bytes of text (about 512), and with three rows that answer `context_hint` about 2,850 bytes (about 777) and 2,670 bytes of text (about 738). The default answer is built in this order (the order in which fields are kept within the budget; a JSON reader sees the structured content's keys in alphabetical order), and about 600 tokens is its size for a settled first turn with nothing to say, not a cap: (1) ids and scope: `workspace_id`, `project_id` and `session_id` at the top level, from what `init` resolved; the workspace's and project's `id` and `name` (and `workspace_name`, `project_name` where the API sends them); `resume_hint`, `run_progress`, `grounding_handle`, a version or rules notice, a post-compaction restore, `scope_alerts` whole, `scope_resolution`, `scope_repairs`, `project_relations`, a `project_routing` that is not confirmed or signals a switch, a `resolved_scope` that is not resolved, the working set's ids, names and suggestions (its `related` list also when it is empty), the index's readiness, `account_learning`, a project brief that is missing and asks to be written, and `notices`: the notes of the text that no other field carries (the state of the index, an update, local changes, the account's context); (2) what to act on at once: `user_preferences`, `matched_skills`, the `context` pack, every critical or high lesson with its whole prevention (`lessons`: title, prevention, severity, most severe first), a decision flagged as conflicting; (3) what the call asked for: every `relevant_context` row with every field (only excerpts are shortened, between whole characters, to 160 characters, and further only while the rows are over 400 tokens), `recent_memory` with `include_recent_memory=true`, whole `recent_decisions` with `include_decisions=true` (an empty list is then in the answer, empty); (4) within the 600: up to three other lessons, cut at a sentence end, and three recent decisions (whole `id`, title). `more` names every field left out or shortened, a `workspace` or `project` record kept without its other fields included.
  - **The text says what the structured content says.** A client that shows only the text (a stdio server returns no structured content for `init`) got the ids and the notes, and none of the preferences, skills, lessons, requested memory or matching rows. The default text is now the notes followed by those lists, each entry on a line (a lesson with its whole prevention, a row with its id, kind, title and excerpt), and the same `more` line. It no longer holds the ready project brief. It is therefore larger than in the first form of this change (about 512 tokens for the small project, about 581 in 1.0.140).
  - **The text of every `init` answer ends with one scope line**: `contextstream-scope: workspace_id=<id> project_id=<id> session_id=<id> related_project_ids=<id>,<id> progress=<json>`, where `progress` is who the session's runs are reported as (compact JSON with its spaces written `\u0020`, at most 1,024 bytes as written: an identity that does not fit is left out, and a reader leaves out a `progress` value it cannot use and still reads the ids); the separate "Live progress identity" line, which only the hooks read, is no longer written (a hook of an earlier version given this server's text-only `init`, or this hook given an earlier server's, learns no run identity from it; the hooks and the server normally run the same binary). The PostToolUse hook reads it when a result carries no JSON, so a session on a stdio server now records the scope and session id `init` resolved, and forgets a related project that left the working set (`related_project_ids` is there, possibly empty, whenever the API sent a working set). A key whose value is not known is left out, and an answer that knows no usable id ends with `contextstream-scope: none`, which says the session has no scope now (the hook then forgets the workspace, project and related projects it recorded and keeps the session id, also when the result carries structured content; in `~/.contextstream/session-scopes.json` the session's entry is removed and its session id kept under `cleared_sessions`, a key earlier versions ignore, so the file stays one every released version reads, and this version skips an entry it cannot read instead of the whole file); a note added after the tool ran (such as the one for an argument the tool does not have) goes before the line, so it is always the last line of the first text block. The hook reads the line only from an `init` result, only as the final line of its text and from the line's first character, and only when every word is a known key named once with a well-formed id; a line quoted anywhere else (in a `context` or working-set result, or in a row, note or transcript inside `init`'s text) never changes the scope or the related projects the hook records. The run-progress hook, too, reads who the session is and where it works from a text-only `init` only from that line, never from an identity or "Resolved workspace_id:" line elsewhere in the text. A workspace the API names only inside its `workspace` record is now the session's workspace, in the session, the text, the structured content and that line alike; the session and the text used to say no workspace was resolved.
  - **Fields that left the default answer:** the ready `project_brief` (also gone from the text; `project(action="brief")` returns it), `acceleration_layer`, `atlas_remote_layer`, `account`, `activation_telemetry`, `connected_integrations`, `active_reminders` and `stale_reminders_count` (a positive `overdue_reminders_count` stays), `recent_memory` unless asked for, `lesson_warnings` and `high_priority_lessons` as whole records (their title, prevention and severity are in `lessons`), the body, rationale and dates of `recent_decisions`, a confirmed `project_routing` and a resolved `resolved_scope`, `child_projects`, `rules_reminder`, `workspace_resolution`, `initialized_at`, `data`, the description and flags inside `workspace` and `project`, the paths and sources inside `working_set`, nulls and empty lists that were not asked for, and any field not named above.
  - **A client that reads one of them passes `detail="full"` on its `init` call**: the structured answer is then what `init` returned before, and the text is the earlier text, followed by the same lists the default text has, each whole (every lesson with its whole prevention, every decision, memory event and row as the API sent them), and the scope line. With `detail="full"` the API's own defaults apply to the `include_*` arguments. `init(detail="full")` after a default answer is a second initialization, not a read of the first: one more request to the API, for the session's own workspace, project and session id when the call names no folder and no ids, with that call's own arguments. On a connection that keeps no session, pass `folder_path` or the ids again too, as the `more` line says. On a connection whose settings name other ids than the session's, the call is for those ids, as before, and moves the session to them; the answer then says "The session now uses workspace W and project P, as this connection's settings name them." Pass `context_hint` and any `include_*` argument again to get the same grounding; without them the full answer has no matching rows. When the API answers a call for the session's own workspace and project (whether they were carried from the session, sent again as arguments or named by the connection's headers) for another scope, the session stays on its scope and its folder: the answer says which scope it is for and which the session stays on; the answer's own ids, resolved scope, working set, `project`, `project_name` and `project_routing` (and `workspace`, `workspace_name` when the workspace differs) are under `answered_scope`, in the default answer and the full one; and the top-level ids and the scope line name the session's scope. A session with no workspace and no project has nothing to keep: it takes the scope such a call resolves. Nothing of an answer is kept between calls, so one caller of a shared server can never be given another caller's answer, and a session that dropped its project (`project(action="forget_local")`) is not given the old project back.
  - **An `init` that carries a message is answered for that message.** On a session that was already initialized (a stdio server initializes by itself at startup), `init(context_hint="...")` or `init(include_recent_memory=true)` without `folder_path` used to return only `"cached": true` and the scope, while the hooks counted the message as grounded. It now initializes again for the session's scope and returns the rows, lessons and memory for that message: one `POST /session/init` and the workspace and project lookups of an `init`, where there was no request. An `init` with no `context_hint`, no `include_*=true`, no `folder_path`, no `force` and no `detail="full"` is still answered from the session with no request.
  - **Lessons are told apart by id, never by title.** Two lessons with the same title and different preventions are both shown; a lesson with a prevention and no title is shown; when the API sends a short record and the whole record of one lesson, one lesson is shown, with the whole text and the more severe of the two severities. A `high_priority_lessons` record that names no severity is shown as a high lesson, whole. They are sorted by severity before duplicates are dropped.
  - The schema says of `include_recent_memory` and `include_decisions` what leaving them out does (they were described as "default true"; the default answer never held them whole). The request `init` sends to the API is unchanged for a first call.
- **The four tool definitions Claude Code loads from the start have token budgets.** `search` is 718 o200k tokens (805 before; its description 90, 127 before), `session_capture` 450 (462), `init` 426 with its new `detail` argument and include arguments that say what leaving them out does (395 before), `context` 396 (unchanged): 1,990 together, 2,058 before. `search`'s description no longer repeats the list of modes that its `mode` argument gives, and the descriptions of `query`, `intent`, `tokenizer`, `limit`, `file_types`, `include_memory`, `include_vcs`, `content_max_chars` and `cursor` say the same in fewer words (`limit` and `content_max_chars` no longer name the configured default they fall back to); no argument, default or accepted value changed. The same four tools stay loaded from the start.
- **The session-start hook writes less into a Claude Code session that loaded the rules, and the first prompt's hook does not repeat its standing rules.** For a linked folder with its index built and three recent decisions, the session-start text was 881 bytes and is 434: the `init` call with the folder's path, workspace id and project id, one line on the index, and the recent decisions. Gone from it: the title line, the sentence before the call and the paragraph on how to start, which the rules say. The recent decisions are named as before (the first three), and beyond those every decision flagged as conflicting with another is named with what it conflicts with, however many there are: the prompt hook's own answer may carry none of them. Standing rules (`[PREFERENCE]`, `[LESSONS_WARNING]`, `[COACHING]`), lessons, plans and tasks are printed as before. The remote-checks paragraph is 371 bytes (603 before) and asks the same; the two index lines are shorter for Claude Code and Cursor. After writing its text, the hook records the standing rules it printed as delivered, so the first prompt's hook does not print them a second time and adds no "shown earlier" line for them; every line session start did not print is delivered as before, the API's `[DECISION]` lines among them. In a session with five preferences, five lessons, a coached block and three decisions that prompt carries 337 bytes. A prompt with nothing new adds no context.
  - **Session start counts as delivered only what it has reason to believe was shown.** Whether a host shortens a long hook text is not known for every host (Codex passes 10,000 bytes whole), so the standing rules session start printed count as delivered only when its whole text is within 10,000 bytes; above that the first prompt prints them again.
  - **In Claude Code and Cursor, a session's state that another hook holds no longer keeps a hook's text back.** The session-start hook reset the session's standing window before it printed anything and waited for the state's lock without limit, so a resumed session could be given nothing until the client stopped the hook. It now first leaves word beside the session's state that the old window is gone (a file written without the lock, which cannot wait or fail), then prints, then records the new window and takes the word back; a session start stopped at any point before its record leaves the next prompt delivered in full. The session-start and prompt hooks together wait at most one second in one run for the session's state, for the session-start hook's init gate and for a live run's state; when the wait runs out that record is not made and the text is printed all the same.
  - Codex, and Droid, Qwen Code, Gemini CLI, Copilot CLI and Kimi Code, are sent what they were sent before, at session start and with their first prompt, and their hooks wait for the session's state as they did. Cursor's session-start text changes only in the two index lines. A prompt in a session whose session-start hook did not run gets what it got before.

## 1.0.144

- **Release downloads come from `https://cs.contextstream.io/mcp`, the release bucket's own domain, not its rate-limited development address.** Downloads from that address often crawled: from one host, 10 of 25 downloads of the 44.8 MB 1.0.142 binary ran at 0.1 to 1 MB/s, taking from 44 s to over two minutes. The npm launcher gives up on a download after 30 s and `contextstream-mcp update` on Windows after 120 s, so both could fail. The same file from the bucket's own domain took 0.3 to 0.9 s each time. This covers `update`'s version check and its Windows download, the npm launcher, the version checks of `help` and `session`, `release-install.sh` and the release's own check of the published files. On Linux and macOS, `update` runs the installer from contextstream.io, which changes separately.

## 1.0.143

- `search` in auto mode answers who calls a function from the code graph: the questions "who calls X", "what calls X", "callers of X", "find callers of X", "where is X called (from)" and "where do we call X", with X written as code (`parse()`, `handle_request`, `CheckPullMergeable`, or a graph id such as `store/repo.go::Repo.Save`). The answer lists each caller with its file and the line where the caller is defined, covers the session's own project only and says so, and its structured half carries `source: "code_graph"`. On a local checkout the graph is asked only when the checkout's own config binds its root to that project (linking the folder or indexing it writes that; a git worktree or a submodule inside another checkout is a checkout of its own), and the answer's paths are relative to that root. Everything else is the ordinary search, as before: any other question, a request that names another project or a mode other than `auto`, a format other than `minimal`, `explain: true`, and every answer the graph cannot give for sure.

## 1.0.142

- A session capsule made for someone else (an `audience` other than `self`) no longer asks for your personal decisions, events and docs. `capsule(action="create", scope="session")` sent `include_personal: true` whenever the call did not set it, whatever the audience, which the API could read as your choice to share them with that audience. A capsule for yourself (no audience, or `self`) still asks for them, and a call that sets `include_personal` sends its own value.
- **Factory Droid, Qwen Code, Gemini CLI, GitHub Copilot CLI and Kimi Code get their ContextStream context from hooks.** A session in one of them had only its rules file until now. Setup now writes each of them two hooks, one when a session starts and one with each message, which hand the session what a Claude Code, Cursor or Codex session gets from its hooks: the workflow, your lessons, preferences and decisions, open work, and notices from other sessions. Each client was checked with its own program and a local stand-in for the model (Droid 1.26.0, Qwen Code 0.29.3, Gemini CLI 0.72.0, Copilot CLI 1.0.119, Kimi Code 2.9.0).
  - **Where they go:** Droid's `~/.factory/settings.json`, or its `~/.factory/hooks.json` for an event that file defines (Droid then runs only the hooks in that file); Qwen Code's `~/.qwen/settings.json`; Gemini CLI's `~/.gemini/settings.json`, under `SessionStart` and `BeforeAgent`; a file of their own for Copilot CLI, `~/.copilot/hooks/contextstream.json`; two `[[hooks]]` tables in Kimi Code's `~/.kimi-code/config.toml`. Your own hooks and settings stay as you wrote them. `uninstall` takes out only ContextStream's, and puts a file back byte for byte when nothing else in it changed since setup.
  - **When they run:** Gemini CLI runs hooks only in a folder you have trusted, and says nothing when it skips them. Kimi Code hands a hook's text to the model from version 2.9.0 on (2.8.1 runs the hooks and drops their text), and Copilot CLI the per-message text from 1.0.65 on. Setup says so when it writes them.
  - **The calls are ones the client can make.** The text names ContextStream's tools as each client lists them (`contextstream___init` in Droid, `contextstream-init` in Copilot CLI, `mcp_contextstream_init` in Gemini CLI, `mcp__contextstream__init` in Qwen Code and Kimi Code), short names included, and tells Droid and Qwen Code how to load them from behind their tool search.
  - **They never cost you a message.** A hook answers with context or with nothing, always exits 0, and ends itself before the client stops waiting for it. A helper that is missing or fails answers with nothing as well: Gemini CLI refuses every message when a hook fails with text.
  - **Nothing twice.** A resumed session still holds what the hooks said, so its next message gets a one-line reminder instead of the whole text again. Gemini CLI gets the session-start text with the next message's, after your words: put in front of them, as Gemini CLI does with a session-start hook's text in a run without a terminal, it left your first message out of a resumed session.
  - **Rules:** the global rules file of Droid, Qwen Code and Copilot CLI drops its "Without hooks" section, since their hooks always run; Gemini CLI's and Kimi Code's say when hooks run there. A project's `AGENTS.md`, which other clients read too, is unchanged.
  - **`doctor`** checks each client's hooks: missing, out of date, registered twice, shadowed by Droid's `hooks.json`, switched off by the client's own switch (Droid's `hooksDisabled`, Qwen Code's `disableAllHooks`, Gemini CLI's `hooksConfig`, a Copilot CLI file's `disableAllHooks`), or turned off by a Kimi Code `[[hooks]]` entry with a key Kimi Code does not accept. For a switch or an entry of yours it says what to change, and `setup` says it too for Kimi Code.
  - Not checked: Windows (the commands are written for it but were not run there), Copilot in VS Code, and Droid's interactive client. Devin Local, ZCode, Muse and Antigravity are not part of this change.
- The session-start hook uses the API address saved with the key in `~/.contextstream/credentials.json` when nothing else names one. It sent that key to `https://api.contextstream.io` whatever the file said; the prompt hook already used the saved address.
- **Codex gets its ContextStream context from hooks.** Setup now writes two more hooks to `~/.codex/hooks.json`, under `SessionStart` and `UserPromptSubmit`: the hooks that hand a Claude Code or Cursor session its lessons, preferences, decisions and open work at its start, and what applies to each message. A Codex session had only its rules file until now, so it learned any of that only when the model made the `init` and `context` calls on its own. Measured with Codex 0.173.0:
  - **Codex runs a hook only after you approve it**, and skips an unapproved or changed one without a word. Codex asks at its next interactive start ("Hooks need review"), and `/hooks` shows them at any time. `setup` and `update-hooks` say on every run which of the two still wait, and `doctor` warns and names them until Codex has them. A `codex exec` run never asks: it gets the hooks once they are approved in the interactive client.
  - **The text arrives whole.** Codex passes a hook's text to the model whole up to 10,000 bytes and cuts the middle out above that; a session start in a project with a few lessons and plans is already past it (11,109 bytes in the checkout this was measured in). Both hooks set `additionalContextLimit` to 6,000 tokens, which Codex honours as 24,000 bytes, and every ContextStream hook for Codex now ends its text at a whole line under what Codex passes, with a line that says the rest was left out.
  - **The calls are ones Codex can make.** Codex lists ContextStream's tools by their own names (`init`, `context`), so the hooks' text names them that way, not with Claude Code's `mcp__contextstream__` prefix.
  - The two hooks tell Codex from Claude Code by what each sends (Codex names its model and keeps its transcript in a `rollout-` file; a prompt carries a `turn_id`), so one command serves both. For Codex they do not gate a tool call and keep no transcript of the session.
  - An install from before gets the two hooks when its hooks are next refreshed (`update`, `setup`, `update-hooks`, `doctor --repair`); `doctor` reports a `hooks.json` without them as out of date. Your own hooks under those events stay first and as written, and `uninstall` takes out only ContextStream's.
  - Codex's own rules file (`~/.codex/AGENTS.md`) now says that the hooks run only once approved and how to tell, and asks for the two calls either way. A project's `AGENTS.md` and every other client's rules are unchanged.
- **Every client gets one short rules block.** Setup wrote a 62 to 66 KB block for 15 of the 22 clients (56 KB for Kilo, 46 KB for Roo). Codex stops loading a project's `AGENTS.md` at 32 KiB, so it cut the block in the middle and loaded neither the project's own notes after it nor a nested `AGENTS.md`; Antigravity cuts a rules file at 24,000 bytes. Every client now gets the short block, 6.9 to 9.7 KB, with a section of its own: a "Without Hooks" section for clients without hooks (`init` first and `context` on each later message, each with its reason), and each client's own tool names for Windsurf, Cursor, `AGENTS.md` agents and Copilot. Copilot's section says how to reach the tools its surface hides (`execute_operation`). Reads are written with `memory_read` and `session_read`, the past-session steps (`recall`, `search_transcripts`, `get_transcript`) are in the block, and the reference line names its topics. `.contextstream/rules.md` holds the same short block. Run `contextstream-mcp update` to rewrite the installed files. The long forms are still returned by `help(action="editor_rules")`.
- `help(action="reference")` returns its text in the structured answer too. A client that shows the model only the structured answer (Claude Code over HTTP) received the topic list and no text.
- On hosted MCP, a search from a session with no project says so: a `[NO_PROJECT]` line, in the text and in `scope_widened`, says the search covered every project in the workspace and names the call that sets the checkout's project, `init(folder_path="...")`. Such a search used to return other projects' rows with nothing saying so. An exhaustive search with no project names that `init` call before `project_id` and before its list of projects, and says the list is in no order.

## 1.0.141

- `memory(action="search")` shows in its text the part of each memory hit's own text that answers the query: an event's content and a decision node's details (an event showed its title only, a node its summary again). For a question that asks why, the sentence that gives the reason comes first, with the sentence before it when room remains; a cut is marked with "..." at both ends. A note written by a session's stop hook shows its message, also when it arrives cut, never its JSON; a note without a message shows its title. Each hit shows at most 400, 240 or 160 characters as the answer holds up to 3, 6 or more hits, and the whole answer at most 1,600 characters of them; the structured half is unchanged.

## 1.0.140

- `graph(action="usages")` asks the graph for up to 100 callers (the API's maximum; it answered with 25 before, because the limit was not sent), sends a `limit` the caller gives, and says "at least N … the list may be longer" when the page is full instead of stating the page length as the count. Its text lists every row the graph returned (it showed the first 20 and "... and N more"), each as `path:line  Name` with the using element's name, its node type when it is not a function and the kind of edge when it is not a call, and its first line says that a row's line is where the using element is defined, not the line of the use.
- A ticket, handoff, incident, release or other `entity` record is found by the start of its id (8 to 35 hex digits, with or without dashes) wherever it sits in the listing. The server read only the first 500 records, so in a workspace with more, a short id of an older record was answered "none of the tickets listed for you starts with it". It now asks the API for the ids that start with the reference (`id_prefix`), and against an API that does not filter it reads every page, eight at a time, up to 10,000 records. `progress(ticket_id=...)` finds its ticket the same way.
- When the listing holds more than 10,000 records and none read starts with the reference, the answer says how many were read and that there are more, instead of saying none exists.
- A short id given without a project is looked for in the whole workspace, so a ticket of another project is found by the start of its id. A title given without a project is looked for in the session's project first and then in the workspace; delete, archive and other destructive actions still take only a whole id or an exact title.
- `memory` finds an event or a node by the start of its id (`get_event`, `update_event`, `delete_event`, `get_node`, `update_node`, `delete_node`, `supersede_node`) wherever it is in the workspace and whichever project it is in, when the API filters its listing by `id_prefix`. Against an API that does not, a short id is matched among the newest hundred records as before. Docs, decisions and plans are still matched among the records listed.
- On hosted MCP, `project(action="ingest_local")` is no longer refused: it is handled as `project(action="index")`, which asks the sync bridge on your machine to upload the checkout and reports the index's state. The answer says so on its first line and carries `handled_as: "index"`. The gateway still never reads, or looks for, a path a caller names on its own disk, and `project(action="index")` no longer does either.

## 1.0.139

- **Search answers are compact by default.** A search that names no `output_format`, and the `minimal`, `paths` and `count` formats, answer with their results and with what changes how far the results can be trusted, and nothing else. An answer in which nothing is abnormal starts with its results.
  - **Gone from these answers** (they said "all is normal" on every answer): `active_index_repair` unless a repair was attempted or left a note, `scope_reliability` unless the scope is not ok, `scope_diagnostics` unless the scope is invalid or was repaired, `search_explainability`, `skills_enrichment`, `memory_inclusion`, `hot_path_hint`, `why_this_result`, `index_generation`, `index_source`, `result_generation_min`/`max`, `project_index_state` when ready, `scope_valid` when true and `scope_reason` with it, `fallback_used`/`fallback_reason` when no fallback was used, the project ids and `resolution_rank` unless the project was corrected, `has_more` when false, empty lists, `session_dirty_files` (replaced by `local_changes`: a count and the first three paths).
  - **Kept, and said before the rows in the text:** a warning about the scope, the project, the index or the budget; a fallback the server used and its reason; `checkout_note` when files changed in this checkout may not be in the index yet, or the service did not confirm it searched the checkout; a linked workspace or related project that was not searched; `mode` when the tool chose or changed the mode and `mode_note` when another mode answered than the one asked for; the literal account when the scan was incomplete, searched only a fragment of the query or ignored case; `confidence: "low"` when the server found the top row of an exact-text search does not hold the text, or did not check it; `unverified: true` on a row the server did not check against the query (the pattern lane's `literal_verified: false` with no `literal_match`); a row the server checked and found without the text keeps `metadata.literal_match: "none"` and is marked "does not hold the query text" when another row of the page holds it; `query_note` when the query holds the marks of a pattern and was searched as text.
  - **Rows** keep `file_path`, `start_line` (also when the API put it in the row's metadata), their text (`content` or `snippet`) and symbol (`breadcrumb`), `project_id` when the row is from another project, and of the row's metadata `literal_match`, `duplicate_count`, `duplicate_locations`, `content_start_line`, `exact_search_only` and `literal_verified` when false. `minimal` rows carry no text and no `end_line`, on the hosted server and on a local checkout alike. `location` (it repeats file and line), `id`, `language`, `chunk_type` and the rest of the metadata are in the complete answer. A score is shown, as the API gave it, when the rows' scores differ by a fifth of the top score or more. A `paths` answer is its `paths`; a `count` answer its `count`.
  - **`literal_match`** keeps `found`, `complete`, `statement`, `lines` and `files` when found, `incomplete_reason`, and `whole_query`/`text`/`case_sensitive` when only a fragment was searched or case was ignored. An incomplete scan that names its reason is said in one sentence that keeps those facts.
  - **To get the previous answer back:** pass `explain: true` (any format), or name `output_format: "full"`. Both return the complete answer's fields, on `search` and on `search_semantic`, `search_hybrid` and `search_keyword`, whose schemas now list both arguments; they do not restore the previous routing or row order. A script that reads one of the fields above from a search that names no format, or from `minimal`, `paths` or `count`, needs one of the two.
  - **One format for both halves.** A search that names no format follows the compact format it resolved to (`minimal` for an exhaustive search of an identifier, `paths` for a refactor search of one), in the text, the structured answer and the answer kept for a repeat. A `count` answer is its `count` (the API's count, else its total, else the rows sent), with no rows beside it, and a lower bound reads "At least N matches".
  - **Scores and provenance.** A row's `score` is the API's own or absent: the tool's re-ranking orders rows without writing a score into them. A row the tool found itself in the local checkout carries `source` (`local_ripgrep`, `local_filesystem`) and no score.
  - **Order.** When the server's literal check found the whole query, the rows it labels exact come first in the API's order, then the rest in the API's order. A question, or four or more plain words, keeps the API's order and is never re-ranked as a symbol lookup.
  - **Under a size cut** rows go before what says whose they are and whether they were checked: `project_id`, `unverified` and a row's verification metadata are kept while the row is, and the top-level caveats while any row is. One oversized caveat is cut, with an ellipsis, and evicts no other.
  - **Paging after a cut for size, in every format (`full` and `explain` too).** A cut keeps the rows the API sent first, not the rows the answer ranks first (shown in the answer's order), and drops rows found in the local checkout before any other; a row the answer ranks first can therefore move to a later page. `next_offset` then points at the first row left out, so following it returns every row once: a cut last page carries `has_more: true` and a `next_offset` the API did not send. The text does the same for a text-only client: a page cut for its budget lists the API's first rows, says in its header how many it lists and says where the next start, and the text's budget leaves room for the structured half, so the final size cut no longer cuts the text's last rows or its offset line. A cut `paths` answer of an exhaustive search (whose page counts files) points past its kept paths; of a ranked or pattern search it has no `next_offset` and says in `continuation_note` to ask again with a smaller limit. `structured_budget` gains `paths_omitted`; the cut can set `continuation_unavailable` when not even the page's first row survives.
  - **Folded rows.** A file-level row folded into a chunk row of its file no longer gives that row its score, and rows of different projects are no longer folded when a row names its project at its top level.
  - **Auto mode** reads a question by its first word, not its first letters (`island`, `listing page`, `docker compose config` are no longer sent to semantic), and no longer sends to pattern mode a name ending in `$` (`destroy$`), Rust's `?` after a call, a closure, a bracket with a hyphen (`[data-testid]`, `dp[i-1]`), `*args`, `**kwargs`, a pointer type (`char*`), optional chaining (`data?.json`), a two-part namespace (`App\Services`) or a union type after an annotation (`x: string|undefined`).
  - **A degraded answer** says so in one line before its rows (`[DEGRADED]`, with the server's statement, or its reason codes when it gives none, cut to 240 characters) and in `degraded: true` and `degradation_reason`, and is not kept by the tool's answer caches; a normal answer says nothing of it. Both shapes the API sends are read: `degraded: true` with `degradation_reason` (guided), and `degraded: {reasons, statement}` on other code searches, flattened to top-level `reasons` and `statement` in `minimal`, `paths` and `count`. Anything else (null, false, an empty object, empty `reasons`, a string) is not degraded and never fails the search. A row's `metadata.lexical_sparse_fallback` is kept.
  - **A refactor page cut for size** no longer hands on the API's `next_cursor` (it starts after the API's whole page and would skip the rows the cut left out): it gives `next_offset` at the first row not shown, or says to ask again with a smaller limit, in `continuation_note`.
  - **Searched as names, with the way to ask for the pattern:** `file?.rs`, `src/mod?.rs`, `get(_mut)?`, `[a-zA-Z]` and `test*` are each read as code as often (optional chaining, an optional call, an index, a pointer type) and are searched as text in auto mode; the answer says `mode="pattern"` matches them as a pattern.
  - **Known limit:** under exact token enforcement (off by default) a second cut for size moves rows without moving `next_offset`, so the rows between are skipped. Do not switch enforcement on until that is fixed.
  - **Confidence.** `confidence: "low"` says the server found the top row does not hold the text, or did not check it; a low score alone does not set it.
  - **A reply that is not a search answer** (a success status with none of `results`, `paths`, `count` or `total`) is an error that quotes what the server said, not an empty page.
  - **Rows of linked workspaces and related projects** are listed on evidence: their own text holds the query (quoted text as written), the server labelled them, their path is the query, or, in a pattern search, the server checked them or the pattern matches them. A row the server did not check says so (`unverified`); one it checked and found without the text is not listed. A linked workspace is the one its id names; a related project that answered in another mode or from a fallback says so beside its rows.
  - **Not covered by the formats above:** `mode: "guided"` has its own answer, and the provider-backed `fuzzy` and vector searches return their own shape and ignore `output_format` and `explain`.
  - **Rust source.** `SearchResult` gains the public field `snippet` and `SearchInput` gains `explain`: code that builds either with a struct literal needs `..Default::default()`, and an exhaustive pattern on either needs `..`. The crates are not published.
  - **Sizes.** On the hosted server a five-result `minimal` answer went from 3.6 to 5.9 KB of structured data to under 1.5 KB, and an answer with no result from 2.4 to 4.2 KB to under 400 bytes. On a local checkout with changed files a five-result `minimal` answer also carries `local_changes` and stays under 1.5 KB with paths of ordinary length (its rows carry the files' paths on disk). An answer whose scan was incomplete, or that names a source it could not search, is larger by that sentence.
- **Linked workspaces and related projects.** A compact answer lists a row from them only when the row's own data shows it is a match (its text holds the query, the server labelled it, or its path is the query), with the matching line and its number. It never says "no match" about rows that were returned: it says how many rows are not shown and that `explain: true` lists them. "No match" is said only when nothing was returned; a workspace that was not read in time, is not readable from this region or shares no code is named as such. The complete answer lists every row as before.
- Fixed: in the compact formats the snippets of linked and related rows were empty, because the row's text arrives as `snippet` there and only `content` was read.
- **What a query is, is decided in one place.** `auto` sends a query to pattern mode only when the whole query is a glob or a regex; a sentence that mentions a glob, a code expression, a URL and a Windows path are searched as text, and the answer says in one line that `mode="pattern"` matches them as a pattern. A dotted key, a path and a scoped package name are searched as exact text. For a question, or four or more plain words, answered by hybrid, the rows come back in the server's ranking and the question is asked once; symbols, quoted and copied text and phrases with code in them keep the tool's exact-text checks.

## 1.0.138

- `session_capture` takes two optional arguments, `rationale` (a string) and `alternatives` (a list of strings; an `{option, rejected_reason}` object is taken too), and sends them with the event in `metadata.decision`, where the API reads a decision's rationale and alternatives. `session(action="capture")` sends them too when it stores the capture as an event, whatever the event's type; a decision with a rationale still goes to the typed decision create, as before, and when the API has no typed route the event it falls back to now carries `metadata.decision` as well as the provenance it had. `memory(action="create_decision")` shares that fallback, so its fallback event carries `metadata.decision` too. A capture without the two arguments sends the same request as before.
- The answer's text is unchanged. Its structured content is the event the API returned, as before, so it holds the reason when the API returns the event's metadata.
- New refusals, each before anything is written: `alternatives` that is not a list (the refusal names the kind of value, never the value), and an alternative that is neither a string nor an object with a string `option` (by `session_capture`, and by `session(action="capture")` when it stores an event; the typed decision create keeps its own handling of list items, which drops such an item, as before). A misspelling of either new name (`rationle`) is refused with the name meant, as other misspelled arguments are; it used to be reported as not read.
- A POST, PUT or PATCH with a body to a memory event or decision route (a capture, a decision create, a fallback event, an event update) is logged by its URL and size, not its body, and an error the API answers it with is logged by its status and code, not its message, which can repeat what was sent: at debug, and in the warning logged for a non-blocking ParserError. The error is still returned to the caller. Reads, lists and deletes under those routes log the API's message as before.
- The two arguments have no size limit of their own, as `content` has none: a request over the HTTP transport's 2 MB limit is refused before any tool runs, and the API's own limits apply.
- Not covered: when the API folds a captured decision into a decision node that already exists, the reason stays on the event and the node does not get it.
- Rust: `SessionCaptureInput` (mcp-tools) has two new optional fields, `rationale` and `alternatives`; code that builds it with a struct literal must name them. `mcp-client` gains `ContextStreamClient::session_capture_with_reason` and `CaptureReason`; `session_capture` and `SessionCaptureParams` are unchanged.
- `memory(action="decisions")` and `session(action="recall")` (and the standalone `memory_decisions` and `session_recall` tools) no longer cut a row's text at 200 characters (160 for a decision's rationale), and neither does the list of decisions and docs in `session(action="ground")`. A text of up to 1,200 characters is shown whole. A longer one is shown up to the last likely sentence end in the second half of its first 1,200 characters (the last word end there when none is found, the limit when there is no white space either; never inside a character or a grapheme cluster), followed by one more indented line such as `[1,188 of the 2,459 characters in this row are shown]`. Sentence ends are found by a small rule on the text as one line: it does not read Markdown, lists or code; it never takes a one- or two-digit number with a full stop (`option 2.`) as a sentence end and takes a longer one (`100.`), and it misses a sentence end after an abbreviation it does not know.
- The counts are of Unicode scalar values of that one field as you receive it: on one line, and without the control characters the server removes from every answer. The row can carry less than the record holds.
- The line names a call for one kind of row only: in a decisions list, a decision node of the listed workspace whose text shown is its `details`, as `memory(action="get_node", node_id="...", workspace_id="...")`. An event-sourced decision, a row of a linked or another workspace, a deleted row, a rationale and every recalled row (events, decisions, docs, transcripts, snapshots) get no call. A recalled row that is cut gives its id instead (`; id: ...`), so the record can be found again.
- One of these answers shows up to 18,000 characters of the texts longer than 200 characters as described above. From the first such text that does not fit, each such text shows its first 200 characters at most, cut the same way (at a sentence or word end), as much as it showed before this change, and its line says so and how to read more: the call or id above, and in a decisions list `the list goes on from here with offset=N`. So the texts longer than 200 characters take at most 18,000 characters plus 200 per row after the limit is reached. A text of up to 200 characters (a rationale too) is shown whole whatever the answer holds and is not counted against the limit. The limit is on these texts, not on the size of the answer: titles, ids, dates and a recall's code matches are outside it.
- Rows, their ids, their order and the structured content of these answers are unchanged. A text of up to 200 characters arrives exactly as it did, except a rationale of 161 to 200 characters, which is now shown whole (it was cut at 160). A row text that itself starts with `[` cannot be told from the line under it by its first character. In a recall that is answered with grounding labels instead of row text (when its grounding selection is not in shadow mode), none of this text is shown, as before.
- `questions(action="tables")` lists the decision tables you can see, each with its `table_id`, rows, questions and first columns; a saved question runs over one with `source={"kind": "table", "table_id": "..."}`.

## 1.0.137

- A remote check whose connection breaks mid-run now joins the run again and continues its output, instead of ending without a result; a run that cannot be joined says how its stream ended.

## 1.0.136

- `contextstream-mcp doctor` and `setup` no longer stop with no output when a Codex hook exits before reading its input.

## 1.0.135

- Files Git tracks are indexed even when .gitignore, .git/info/exclude or a global excludes file lists them. The repository's own .ignore, .contextignore, .p4ignore and .contextstream/ignore still keep files out.
- An edit to any text file the full scan indexes (for example .tmpl, .gohtml, .mod or .conf) now reaches the index right away instead of waiting for the next full scan.

## 1.0.134

- On the hosted server, each search also records the API's own stage timings for every request it makes, how long each answer body took, and the requests of the related-project searches (stage names and numbers only, never your query or paths).

## 1.0.133

- After a shell command changes files or a turn ends, the index upload runs in the background so work can continue.
- A new session's first message needs one ContextStream call: `init` with a context hint grounds it, and `context` is used from the second message on.
- Session start no longer repeats the workflow when your global rules file already holds it. The rules text changed, so run `contextstream-mcp update` to refresh installed rules.

## 1.0.132

- Claude Code reads your repository's AGENTS.md again: ContextStream's project block now lives in `.claude/rules/contextstream.md`, and `contextstream-mcp update` moves it there. The rules text changed, so installs show a rules notice until `update` runs.
- The first ContextStream tools (`init`, `context`, `search`, `session_capture`) load without a ToolSearch call.
- Edits no longer wait for the index upload: the edit is recorded at once and uploaded in the background.
- Remote checks run on the hosted runner only when your machine cannot run the check, was slow at it, or has no warm build cache. Set `CONTEXTSTREAM_HOSTED_TOOLS=always` to send every supported check to the hosted runner, as before.
- In a personal mode you chose, a capture you do not mark is yours. Say `is_personal: false` to share it.

## 1.0.131

- Search answers no longer wait up to 2.5 s for related projects. The searches of the related projects in your working set now start beside the main search, and the answer waits at most a quarter of a second more for them once its own results are ready. Results and ranking for your own project are unchanged.
- Related-project sections no longer go missing: on the hosted server the related searches run with your credentials, an answer that came back without your working set is no longer remembered for five minutes as "no related projects", and a skipped related step says why.
- Related-project searches no longer also search your linked workspaces, whose results were not shown; what you see is unchanged.
- Getting or updating a ticket or other entity by the start of its id or by its title also finds one filed under another project of your workspace when you did not name a project. A named project is still the only one searched, and a removal never acts on a title found this way.
- A refused ticket list filter now names the key, what it takes and the keys the list reads, instead of a bare HTTP 400. A wrong argument type says what the argument takes, and a missing required argument is named.
- Memory node actions take the workspace and project the connection names when the session has none, as the other tools do.
- `context` in fast mode keeps its fast route when it saves the exchange, once the API confirms the save; until then it takes the full path as before.
- `graph(action="entity_upsert")` takes an optional `is_personal`.
- Live indexing: edits made with shell commands reach the index, files restored outside the agent are sent again, and an upload cut at its deadline releases what it held so later edits are still sent.
- Setup's outcome card shows what it found in your repository right away: files, languages and whether it is ready for MachineStream.
- On the hosted server, each API call states the caller's deadline, and each search records where it spent its time (stage names and numbers only, never your query or paths).
- The macOS binaries now build byte-for-byte the same from the same source.

## 1.0.130

- Try ContextStream as a guest inside your editor, with no sign-up. Setup's first choice is "Try it now as a guest", and with no credentials `init` offers the guest route first. `account(action="start_guest")` saves a guest key and the full tool set turns on in the same session.
- During a guest trial the tools show one short trial line per session and a notice at 50%, 20% and 5% of credits left. When credits run out or the project limit is reached, the answer says the work is kept and gives a link to keep it on a free plan in one click.
- Against an API without the guest routes, nothing changes: no guest offer is shown.

## 1.0.129

- No git command the server starts can leave `.git/index.lock` behind in your repository. Every git call it makes now runs with optional locks off. Before, the background indexer's `git status` could be stopped at its time limit and leave an empty lock file that then blocked your own git commands.
- The capsule tool no longer offers scheduled refreshes (`action=schedule`, `cron`, `refresh_shares`); nothing ever ran them. A caller that still asks for one gets the answer that scheduled refreshes are not available, marked as an error and not retried.
- `capsule(action="schedule_list")` shows each stored schedule's status and says it never runs. Stored schedules can still be removed with `delete(action="capsule.schedule_delete")`. Older API answers behave as before.

## 1.0.128

- A ticket made with `entity(kind=ticket, action=create)` that is assigned to a team, or to a member other than the caller, is now saved as shared when no visibility is stated, so the people it is assigned to can see it. A stated `is_personal` always wins. With no assignee, or assigned to the caller, the mode's default applies as before.
- The answer says why a ticket was shared, for example "Shared because it is assigned to ... and no visibility was stated".
- Leaner always-loaded rules for Claude Code, Cursor and Windsurf (editors with hooks): the rules block keeps the six-step workflow and a short list of working rules, and the long sections move to `help(action="reference", topic=...)`. The Claude Code block drops from about 13.8k to 1.6k tokens. Editors without hooks keep their rules unchanged. Installed blocks show as stale and `update-rules` rewrites them as before.
- `init`, `context` and `search` keep every parameter with shorter descriptions; their full manuals are `help(action="reference", topic="init" | "context" | "search")`.
- The hook's "call context" tip before a tool call is shown at most once per editor session instead of on every prompt.

## 1.0.127

- A file the server refuses is no longer recorded as uploaded. It stays out of the index's file record, is not resent while it is unchanged, and is sent again once it changes.
- `index`, `ingest_local` and `index_status` name each refused file and the reason in plain words. When the server counts refusals without naming them, the scan is reported as partial and incomplete.
- Older API answers behave as before.

## 1.0.126

- Personal knowledge stays personal. `memory(create_node)` (and its alias `create`), `memory_create_node`, `memory(import_batch)` and `memory(supersede_node)` now send the node's visibility, so a node made in personal mode or with `is_personal` set is saved as personal instead of for the whole workspace. In personal mode a new node is now personal, like the tool's other creates.
- A decision's answer prints its stored visibility when the API returns one.
- `import-local-memory` creates each node it imports from your local Claude auto memory as personal, and says so in its output. Nodes imported by earlier versions keep the visibility they were saved with.

## 1.0.125

- Plans say who can see them. `get_plan`, `capture_plan` and the plan lists print "Visibility: team" or "Visibility: personal", so an agent that saves a plan for the team can confirm from the read-back that it is shared. It needs the matching API, which is live; with an older API the line is simply not printed.

## 1.0.124

- A lookup that names nothing now says which argument named nothing, that the same call will get the same answer, and the next step (the whole id and the listing that shows it, or the call that opens the record the value may be). Agents stop retrying a lookup that cannot succeed.
- One rule for the start of an id (8 or more hex characters) across entity, progress, coordination, memory, session plans and lessons, and decisions: a read or a non-retiring update resolves it when exactly one record from your own listing starts with it; several are answered with candidates (reason `id_prefix`); a delete, supersede, complete or retiring status change still needs the whole id.
- `entity` resolves id prefixes, and its refusal names `id`.
- The session-end hook reads Claude Code session files as Claude Code writes them, so the session-end record is stored again, and it stores names and counts only.
- The pre-compact hook shares that parser and sends names and counts only: no tool inputs, tool-result previews or file paths.

## 1.0.123

- Resume now sees a session that edited files. The Claude Code `Stop` hook names the turn's file edits (`Edit`, `MultiEdit`, `Write`, `NotebookEdit`) on the reply it records, so `session(action="resume")` returns that session instead of skipping it as a short one. Only tool names are sent: never inputs, paths or results. A turn that only answered a question is recorded as before.
- Automatic index uploads keep the proof they need to verify the next response when a status read is inconclusive, and unsuccessful idle reads are paced by one deadline per checkout.
- Retry state stays bounded: one verification deadline per checkout, at most 4,096 deletion timers, swept on access and when the watcher starts.
- A deletion for a path recreated while a request was being prepared is withdrawn before it is sent, and the path stays eligible for the next pass.
- The PostToolUse hook no longer spends its whole budget waiting for the dirty-file ledger: after a bounded wait it saves the edit to a separate retry folder (files created with mode `0600`), and the next drain folds it in.
- `forget_local` keeps the checkout bound while uploads are pending, and clears the local association when the checkout or the write outcome cannot be resolved.
- `sha2` is updated from 0.11.2, which was yanked, to 0.11.3.

## 1.0.122

- Automatic uploads from `watch`, the keep-warm daemon, the dirty-file drain and the PostToolUse hook no longer resend content the server already has, and no longer repeat deletions. This builds on 1.0.121's shared record of content hashes.
- Automatic retries back off per path, from 15 seconds up to 5 minutes. Real edits are never delayed by the backoff.
- A deletion is declared once, and retry deadlines are shared across processes under the checkout lock. File edits are sent separately from deletions, so a refused deletion never holds back an edit.
- An upload whose answer was lost is kept in a journal and is not counted as sent until it settles. Accepted job ids are saved before the next request, and paths and deletions are checked again under the project lease before they are sent.
- A full snapshot is sent only after one complete pass over the checkout. Unreadable local state is archived whole and ingest carries on with what it has, instead of rebuilding it.

## 1.0.121

- Automatic index uploads from `watch`, the keep-warm daemon and the dirty-file drain no longer re-send files whose content has not changed: the three share one checkout-scoped record of content hashes and accepted uploads, so a touched but unchanged file, or a file one of them already sent, is not uploaded again.
- A deletion is declared once. A temporary file that appears and disappears before an upload is no longer reported as deleted, and a path that comes back after a committed deletion uploads again.
- Automatic uploads are paced: at most 20 files per batch, at least three seconds apart for each project.

## 1.0.120

- A running `contextstream-mcp watch` now stops within about 5 to 10 seconds once its `~/.contextstream` folder is gone or was re-created, or once its own binary has stayed missing from its path. Before, the watcher's ledger and heartbeat writes re-created the folder, so a watcher whose home was deleted kept running. `CONTEXTSTREAM_WATCH_ENABLED=false` (also `0`, `off` or `no`) now turns the watcher off, alongside `CONTEXTSTREAM_WATCH=0`.
- Rust dependency updates: hyper 1.13.0, clap 4.6.10, toml_edit 0.25.21, anyhow 1.0.105, sha2 0.11.2, ignore 0.4.35, walkdir 2.5.1, regex 1.13.2 and globset 0.4.22.

## 1.0.119

- The graph tool's resolve_drift action now reads `resolution` (resolve or dismiss), the word its description uses, as well as `status` (resolved, dismissed or open). Before, `resolution=resolve` was ignored and a fixed finding was recorded as a false positive. A call with neither still records the finding as dismissed, and unknown or conflicting values are refused with the allowed values.

## 1.0.118

- A skill list in a project now shows only that project's skills and skills with no project, in the merged account-level list and in a cached result too. Before, other projects' skills could appear in it as if they were account-level. When this narrowing leaves skills out, the list does not give a total.

## 1.0.117

- A skill name now means a skill of the current project or one with no project, never another project's. Updating, running, reading, sharing, deleting, superseding or exporting a skill by name stays in the session's project, and creating a skill is refused when you can see a skill of that name in another project, instead of moving that skill.
- The entity tool now lists each kind's allowed status values, and an incident's severity values, the same values the API accepts.
- The entity tool says how to add a note to a ticket (description_append), and an update that saves nothing says "Nothing changed".

## 1.0.116

- A run the server ended as lost comes back when the session works again. The server now ends a run that says it works but has reported nothing for two hours, whatever heartbeats arrive. The session hooks used to drop such a run once its keep-alive was answered that the run was lost, so a session whose model never calls `progress` stayed off the floor after a long turn. Now a run answered as lost (`lost: true`) is kept and no longer beaten, and the session's next prompt or tool call reports that it works, which brings the run back. A turn's end reports nothing for it, a session's end does not overwrite the server's ending, and a run someone ended on purpose is dropped as before.

## 1.0.115

- Handoffs list the fields they keep, including verified facts, eliminated hypotheses, blockers, validation and environment. Reading a handoff displays each of those lists on its own line, with up to 6,000 characters per value.
- Saved-question review pages explain how many rows need a decision, how many Sure answers were selected for a spot check, and how many already have a person’s call. The summary appears in the text and in the structured `review` field when requesting `questions(action="results", which="check")`.

## 1.0.114

- Reviews say how to name reviewers. The `entity` tool now explains that `kind=review` takes `reviewers` as objects in the ticket-assignee shape, with an example of a team handle (`{entity_type: "team", handle: "@example-org/platform"}`) and a person by email, and that a CODEOWNERS team is `team`, never `human`. Before, an agent asked to "request a review from whoever owns it" guessed plain names (refused) and then tagged the team as a person. Reviewers are passed to the API as given.
- Fields a review does not have are no longer dropped silently. Create and update replies end with "Not saved: ..." naming each field the API ignored (`ignored_fields`), for example `description` (a review's text is `summary`). A field the tool added itself, such as the session's `is_personal`, is not listed.
- A team can be a ticket's assignee. `entity(kind="ticket")` and `session(action="attach_ticket", create=...)` accept `entity_type: "team"` (the API already did), and the ticket summary marks it `[team]`. The `session` and `session_read` schemas gain that one enum value.

## 1.0.113

- Media can be shared with the team. `media(action="index")` (a URL, a local file, or the hosted upload plan), `media(action="upload_url")` and `media(action="complete_upload")` accept `is_personal`, store exactly one matching visibility, and say in the response which one was stored. The new `media(action="update")` changes an existing asset's visibility (and its title, description or tags) through the API's own permission checks and keeps its other tags. Before, every upload made through the MCP stayed personal and nothing could share it, so "index this so the team can find it" left the file visible to one person.
- Skill import passes on where the skills belong. `skill(action="import")` now sends `project_id` (the session's project when none is given), `is_personal` and `status` to the API, and the result says which visibility, project and status were stored. On the hosted gateway a bare `file_path` is still refused, because the gateway cannot read your machine, and the message now says exactly what to do instead: read the file locally and call again with `content` and `source_file`. When both `content` and `file_path` are given, `file_path` is kept as the source name instead of being refused.

## 1.0.112

- On the hosted gateway, `media(action="index", file_path=...)` now starts an upload that the client finishes itself instead of refusing the file. It returns the content id, a presigned upload URL with its headers, a ready-to-run `curl` command (the path quoted safely) and the `media(action="complete_upload", content_id=...)` call that starts indexing. Before, a hosted session could not put a local PDF, screenshot or recording into ContextStream media at all: the only advice was `external_url`, which a local file does not have. `media(action="upload_url")` starts the same upload without a path. Local sessions, and self-hosted gateways with `CONTEXTSTREAM_HTTP_LOCAL_FILES=allow`, upload the file directly as before.
- Updates can change who sees an item. `update_diagram`, `update_doc`, `update_todo`, `update_task`, `update_event` and `update_node` now pass `is_personal` when it is given, so a personal item can be shared with the team. Before, the value was dropped and the item stayed personal, so agents made a team copy and left the personal one behind. The team listings (`team_tasks`, `team_todos`, `team_diagrams`, `team_docs`) work with an explicit `workspace_id` in any account mode; otherwise the error says how to switch.
- Transcripts keep every prompt as typed, in order. A prompt in the middle of a session could go missing, and a short follow-up could be stored with words the user never typed. Prompts and replies now go through a per-session queue that is delivered in order and retried within the hook's time budget, and the stored text is what the user typed; the 16 KiB cap and the scrubbing are unchanged.
- Ten timing-dependent tests are now deterministic.

## 1.0.111

- The Claude Code hook now sends a check that stands beside something it does not follow. It used to leave a whole Bash line as typed when the line also held a here-document, a `$(…)`, a group in parentheses or braces, a comment, a background job or `if`/`for`, so a file edited from a here-document and then tested in one line, or `cd wt && (cargo check | grep error; cargo test | tail)`, never ran remotely. Measured on one busy machine over four days, a check was sent from 247 of the 1,116 lines that held one, and from 395 with this change. It now steps over those parts and wraps each check it finds, with the pipes, redirections and other commands around it as typed. Still left as typed: a command in the background, one that reads its input from a redirection, what a substitution holds, and a line with a `case`.
- A line that names the switch as off runs entirely on this machine: `CONTEXTSTREAM_HOSTED_TOOLS=off cargo test`, or the same with `CONTEXTSTREAM_REMOTE_CHECKS`, the name agents tend to write, whether before the command or exported earlier in the line. `contextstream-mcp run` reads both names in its environment too. Before, the hook read only its own environment, so a switch written on the command was ignored and the command was sent. The session notice now says how to keep one command local.
- A message or an answer a person sends to a run is now shown by one response only. A response gave up its hold on a delivery as soon as the claim came back and before it had shown the frame, so another session waiting for the same delivery could claim it again in between. The response now keeps the hold until the frame is settled.
- The `questions` tool can describe and run over the caller's own mail as a list (`kind: mail`, with folder, query, since, unread and from filters). The messages are read with the caller's own credential and without their bodies, a run over them is the caller's alone and is never written back, and each refusal says what to do next.

## 1.0.110

- With transcripts on, the Stop hook now adds the agent's final reply to the session's transcript (scrubbed, at most 16 KiB), so `get_transcript`, `search_transcripts`, `recall` and the daily recaps see both sides of a session; before, a transcript kept only the person's prompts. With transcripts off the hook adds nothing, and it never fails because of this.
- The `questions` tool (listed only where saved questions are switched on) can run a saved question over the Jira issues the workspace keeps in sync and check a document (text, a Google Doc or a Word file) against requirements, with each answer quoting the passage it rests on. New actions `watch`, `checks` and `take_check` read the nightly watch, list a question's re-checks and take one.

## 1.0.109

- A refresh in a repository whose ContextStream entries hold their key by reference (`${CONTEXTSTREAM_API_KEY}`, `{env:…}`) no longer writes the running account into it without a word. It creates another editor's project entry (such as `.cursor/mcp.json`) with this run's key only when this run's own API shows that this run's key can see the workspace or project the repository names (in `.contextstream/config.json` or its entries' workspace and project ids); otherwise it asks on a terminal, or skips it and says why. The same check decides whether such an entry that runs no binary gets this home's `headersHelper`. An entry with a key held by reference keeps its installation id as written, and `doctor` no longer requires that id to be this installation's. No refresh points a ContextStream binary outside any home (such as `/usr/local/bin/contextstream-mcp`) at a home's binary.
- `CONTEXTSTREAM_WATCH=0`, the one opt-out for the sync bridge, now holds for every command: none starts a `contextstream-mcp watch` or registers or starts its service. `connect` registered and started the service anyway; under the opt-out it now stops before it uses the connection link, and says why. `update` run in a folder that belongs to another user than its home no longer starts the sync bridge: it says so and runs its refresh with the bridge off. The CLI tests use the real opt-out, and a test fails when one of them leaves a watcher running.

## 1.0.108

- An agent connected through OAuth (claude.ai, ChatGPT and Claude Code on the web, all on the hosted server) can now be answered from the Agent Hub, as a run reported with a full API key already could. Every API request says this client carries back what a person sends a run (`X-ContextStream-Receives: deliveries`). On the hosted server, which has no key of its own, the caller's own OAuth token reads, claims and confirms the answers and messages sent to its runs, with each account's claims kept apart, and `progress` shows them as `[PERSON ANSWER]` and `[PERSON MESSAGE]` blocks. When nothing can come back, what `progress` says names the OAuth token too. A server that does not know the header ignores it.
- A new `questions` tool runs saved questions over lists. An agent can find a saved question or copy a starter template, try a version on bison or on mammoth (the second answerer), make it ready and run it on a list: rows given inline, a CSV, a Google Sheet, an Excel workbook, an audience, a Notion data source, a Linear project or a repository's issues. It can then answer a row, read the results, export a run as a CSV, and write a finished run back to a sheet, a workbook or an audience's contacts. It is listed only for a caller whose workspace has saved questions switched on, a pilot for now: the MCP asks the API once per caller and workspace and keeps the answer for 5 minutes. Elsewhere it is not listed, and a call to it says saved questions are not switched on for the workspace yet.

## 1.0.107

- `update`, `setup` and every MCP config refresh (`update-configs`, `migrate-remote`, `configure --api-key-stdin`, `doctor --repair`) no longer switch an existing ContextStream MCP entry to another account without a word. An entry (a project `.mcp.json`, `~/.claude.json` or another editor's config) may hold an API key for a different account than the one being written. In that case they name the file and both accounts by email and ask on a terminal, default No. The key being written is looked up with `/auth/me` only on this run's own API (its saved credentials' URL, `CONTEXTSTREAM_API_URL` or the default). The entry's key is looked up only on the API that entry uses. No redirect is followed. When the two APIs differ, nothing is looked up and the keys count as different accounts ("an unknown account" and "your account"). A key the API does not answer for is an unknown account too. A key held by reference (`${CONTEXTSTREAM_API_KEY}`, `{env:…}`) resolves to whoever runs the editor, so it stays exactly as written, without a word or a lookup; only `--switch-account` puts a literal key in its place. Without a terminal, or under `setup --yes`, the entry stays exactly as it is: its key, installation id, binary (a stdio `command` and `args`, Claude Code's `headersHelper`), API URL and transport. The rest of the refresh applies, and they say how to switch on purpose. A new project entry in a project whose other ContextStream configs, or `.contextstream/config.json`, belong to another account is asked about the same way, and is not created without a terminal. The new global `--switch-account` flag switches without asking, and `update --switch-account` hands it to its config migration. No refresh moves an entry's `headersHelper` or `command` from one home's binary to another home's, even an agreed switch: the entry keeps its binary, and the refresh prints one line naming both paths. Nor does a refresh replace a bare `contextstream-mcp`. The same key, a new key for the same account and an entry with no key are written as before. `configure` replacing the saved key (`--api-key-stdin`, or the API key menu) still puts the new key into every entry that holds exactly the key it replaces, without a question, even when the API now refuses that old key. An entry holding any other key goes through the check. Elsewhere a key the API refuses counts as an unknown account, so `doctor --repair` replacing one needs `--switch-account`.

## 1.0.106

- A read that names a `project_id` from another workspace now uses that project's workspace when the session's workspace is only the connection's default (the `X-ContextStream-Workspace-Id` header, with no workspace passed, no `init`, no task sign-in and no folder mapping). Before, hosted graph reads such as impact and call paths answered "Choose a project for code graph queries" until `init` had run.
- The `graph` tool's description, its unknown-action error and the `help` tool catalog now name the newer graph actions (`hotspots`, `pr_brief`, `health_digest`, `code_drift`, `cross_project`, `contradictions`, `resolve_contradiction` and `resolve_drift`), so clients can find them. The managed editor rules add the questions that lead to them (blast radius, risky files, PR brief, code drift and contradictions) and list `resolve_contradiction` and `resolve_drift` as `graph` writes.

## 1.0.105

- `coordination` `ack` and `dismiss` handed a coordination item's id (the `item=<id>` that opens a `[COORDINATION]` line, or an id from the inbox's items) now act on your open notice about that item, where they used to answer "not one of this session's notices". With no open notice they say there was nothing to do; with notices in several of your sessions and no session named, they list them and touch none.

## 1.0.104

- `memory` `get_node`, `get_event`, `get_task`, `get_todo` and `get_doc` handed an id that belongs to another kind, or to a coordination item or notice, now answer with that record, after "`<id>` is not a <kind>: it is <what>, which <call> reads." The structured result names the asked kind, the record's kind and the call that reads it. An id that matches nothing is refused as before. Only the read getters do this; updates, deletes and completions still act only on their own kind.
- `coordination` with `action: "get"` on an item shows its summary, why it matters, status and linked artifacts, not just its title.

## 1.0.103

- `graph_read` with `action: "code_drift"` reports the total number of open findings next to how many it lists ("Found N ... (showing M)"), shows each finding's id, and points to `resolve_drift` for dismissing or closing one. The total needs a ContextStream API that sends it; otherwise it counts the findings returned.
- `graph` adds a `resolve_drift` action: given a finding id, mark a code drift finding `dismissed` (the default, for a false positive), `resolved` (fixed) or `open` again. It writes, so `graph_read` refuses it.

## 1.0.102

- `graph_read` with `action: "contradictions"` works without a `node_id`: it lists open contradictions across the workspace or project with their summaries, strength and relation ids, and counts and tags those that involve a decision, constraint or lesson. With a `node_id` it reads that node's contradictions as before. The workspace-wide list needs a ContextStream API that serves it.
- `graph_read` with `action: "code_drift"` shows each drift with file and line, kind, the retired value and its replacement, confidence and the retired decision's summary.
- `graph` adds a `resolve_contradiction` action: given a relation id, supersede the older or the newer node, or dismiss a false positive, with an optional reason and an optional drift scan afterwards. It writes, so `graph_read` refuses it.

## 1.0.101

- `graph_read` with `action: "impact"` adds the target's hotspot risk score and tier, open retired-decision code drift (with line numbers), co-change peers, owners, covering tests and cross-service edges, when the server sends them, next to the team knowledge it already showed.
- `graph_read` with `action: "health_digest"` passes `contradiction_limit` to the server and shows active contradictions: the open count, how many involve a decision, constraint or lesson, and the top pairs with their relation ids. No input schema changes.

## 1.0.100

- `context()` keeps a new `[GRAPH_SIGNALS]` block on warm-cache and delta turns, instead of dropping it when the rest of the context is unchanged. A block already shown is not repeated.
- The pre-edit Edit Safety Card (PreToolUse hook) adds the file's hotspot risk score and tier, open code drift on the file (retired values with line numbers), files that usually change with it (co-change peers) and its owners. Signal text is sanitized so it cannot inject bracketed instruction tags.

## 1.0.99

- Code search results now show a `[GRAPH_SIGNALS]` block when the server flags high-risk files among the matches (hotspots, open code drift, untested hubs): up to four sanitized lines with kind, severity, file and summary, and a pointer to `graph_read` (`hotspots`, `code_drift`, `impact`, `pr_brief`) before editing. Additive; older API versions that send no signals render as before.

## 1.0.98

- `graph` and its read-only twin `graph_read` add a `hotspots` action: risk-weighted refactoring hotspots across code and knowledge (complexity and cycles weighed by blast radius, co-change churn, missing tests, open code drift and ownership). Editor rules teach it.

## 1.0.97

- `graph` and its read-only twin `graph_read` add three actions: `cross_project` (the workspace's dependencies across projects: shared HTTP and event contracts, entity links, knowledge shared between repositories), `health_digest` (open code drift, how well decisions are connected, circular dependencies and complexity hotspots) and `pr_brief` (for a pull request's changed files: blast radius, missing co-changes, covering tests, code drift, consumers in other repositories and reviewers by ownership). Editor rules teach them, with `graph_read` and the entity actions.
- Remote checks take commands wrapped in shell (leading variables, `2>&1 | grep | head`, redirects, a trailing `; echo $PIPESTATUS`), and keep the command's exit status through `| head`.
- In Claude Code, a check that ran remotely says so: the command's description, its output and a closing message name MachineStream. Session start mentions a missing local toolchain and prefers `cargo check`, `clippy` and `test` over `cargo build`.
- A check answered from the cache of the exact tree says so plainly, with how long the original run took, so it is not rerun locally.
- Concurrent workspace preparations share one run, and edits start one only when they touch a manifest, lockfile or toolchain pin.
- `remote-checks off` on an account whose policy keeps them on explains the policy and the local `CONTEXTSTREAM_HOSTED_TOOLS=off` override, and fails instead of reporting "on".
- `verify` is not offered over the hosted (HTTP) MCP, which cannot read local checkouts. Cursor and Codex rules show the `contextstream-mcp run -- <command>` wrapper, and setup fetches command hints.

## 1.0.96

- Setup started from MachineStream opens the terminal approval in the MachineStream console. The console shows the same code as the terminal and uses the account already signed in there.

## 1.0.95

- `verify` (also `ms_verify`) picks the checks an edit needs from the project graph, and widens to the full suite for lockfiles, migrations and auth code, and when a task completes.
- A failed remote check lists its new failures first, apart from the ones the base already had, and names a matching lesson, decision or commit when there is one.
- Remote checks run `&&` chains of verification commands from one upload, and report each stage as MCP progress.
- Sessions prepare their workspace on the worker before the first check (`:prepare`, no credits), so the first check after a session starts runs warm; a busy or failed preparation stays silent.
- Verification gates: when a workspace or project turns them on, push, pull requests and task completion wait for a server-verified green check of the exact tree, and name the check that is missing.
- Contract checks: when a check's change touches a shared contract (OpenAPI, protobuf, GraphQL, Avro, SQL or type declarations), the workspace's projects that consume it are type-checked on their default branch with the change applied, and their compiler errors come back with the check. A consumer whose worker could not apply the change is reported unverified, never passed. `CONTEXTSTREAM_CONTRACT_CHECK=off` turns this off.
- Speculative checks (opt in with `CONTEXTSTREAM_SPECULATIVE_CHECKS=on`): after a save and a short pause, the check runs in the background within an hourly credit cap, so the explicit check that follows can come straight from cache.
- `capsule` makes Review Capsules with secrets redacted, and capsules and handoffs show their verification state.
- Verification maps: the directory-to-command map learned from your checks can be read and edited, and an edit takes effect at once.
- `uninstall` mentions leftover credentials only when a credentials file exists.

## 1.0.94

- Remote checks ask Go its version with `go version` and Java with `--version`, then `-version` for Java 8, the way the workers do, so Go and Java 8 sessions can be matched to the right toolchain. A session reports at most 32 tool versions (was 16), enough for every language remote checks run.

## 1.0.93

- Declined remote checks show the worker's reason. `contextstream-mcp run -v` also shows the remote call ID.
- `contextstream-mcp run` fetches missing or stale command hints, including in sessions using the hosted MCP. If the catalog is unavailable, commands run locally and skip catalog requests for 30 seconds.

## 1.0.92

- Remote checks can be turned on from the MCP: `session(action="remote_checks")` shows whether they are on, what they cost, your credit balance and which of the project's languages run remotely; pass `enabled=true` or `false`, and `more_engines` for the extra languages (Java, .NET, Ruby, PHP, C/C++, Bun, Deno, Dart, Elixir, Zig, Swift). The same from a shell: `contextstream-mcp remote-checks [status|on|off] [--more-engines|--no-more-engines] [--json]`. The `check` tool appears or goes away at once, without a restart.
- `contextstream-mcp setup` has a Remote checks step: it finds the languages of the project you connect, says which run remotely, shows the price (20 Context Credits per 10 seconds of run time; exact repeats and checks that run on your machine are free) and your balance, and turns them on with one keypress. Scripted setups use `--remote-checks` or `--no-remote-checks`. `doctor` reports whether remote checks are on.
- When the account is out of Context Credits, a remote check says so and runs on your machine (`contextstream-mcp run`) or tells the agent to run it locally, with where to add credits; the client does not ask again for three minutes.

## 1.0.91

- The `check` tool reports Zig's version from `zig version` and Elixir's from the `Elixir` line of `elixir --version`, as the remote worker records them, so Zig and Elixir checks can run remotely instead of falling back to the local machine.

## 1.0.90

- `memory(action="create_node")` accepts the `goal`, `risk` and `term` node types its schema lists. Before, `risk` and `term` were refused with "Invalid node_type".
- `memory(action="list_docs")` returns previews instead of every document in full.
- Hook reminders (ticket links, plans, skills) show once per session, tool failures are counted once per session and parallel batch, and a session's own saves no longer come back to it as live notices.
- Captures keep `is_personal` instead of dropping it, and results no longer carry the unavailable `current_truth` stub.
- Setup keeps machine-local files out of Git, keeps an explicit `autoMemoryEnabled: true`, and init names a Windows client's folder by its last path segment on a Linux gateway.
- The entity docs describe an incident's lifecycle times.

## 1.0.89

- Dependency updates (jsonwebtoken 12, clap, uuid, notify, ignore, globset, flate2, tokio-rustls, toml_edit).
- The HTTP gateway's own JWT check: with `CONTEXTSTREAM_JWT_SECRET` set to an empty value it now rejects every bearer token (401). Before, a token signed with the empty key was accepted. A non-empty secret verifies as before.

## 1.0.88

- New `capsule(action="live")` makes a Live Capsule in one call, as the web app's Capsules slide-out does: a project (or workspace) capsule with one multi-use link. The result gives the live link (`/c/<token>/live`) to paste into ChatGPT or Claude, the MCP link (`/c/<token>/mcp`) to add as a custom connector named "Live Capsule" (or "Live Capsule - <name>"), a paste-ready message, per-app steps, an `mcpServers` config and `claude mcp add` / `gemini mcp add` commands. The capsule tool can also read a Live Capsule and shows the live and MCP links the API returns.

## 1.0.87

- A bot whose hosted server restarted, redeployed or answered from another replica since it asked a person something now gets the answer. Before, `progress(action="get")` showed nothing and said nothing. A session's default run and its ticket runs are recognised from the run's id. A run opened with an explicit `run_key` is read again by adding that `run_key` to the same `get`. Without that proof nothing is read or claimed, and a run waiting on a person is told why nothing is shown and how to read it.

## 1.0.86

- A person's answer or message that the `progress` tool shows now carries its framed words in the structured result as well (`deliveries[].frame`), not only in the text. Clients that show the model the structured result, such as Claude Code on the hosted server, received the delivery's id and kind without what the person wrote.

## 1.0.85

- Studio email revisions, previews, and test sends use the workspace's newest draft when `campaign_id` is omitted and report its subject and ID. `email_revise` can rewrite the draft and set its subject and preheader in one call.

## 1.0.84

- Email in the studio tool is complete: audiences with a purpose (test or production), contacts and CSV import with a consent source, segments, who a campaign reaches now (`email_recipients`), A/B subject tests (`email_ab`), templates, pausing and resuming a send (`email_pause`, `email_resume`), the unsubscribe report, the webhook's verdict (`email_diagnostics`) and the connection's status (`email_connection`).
- A send, a resume and an import are held to what the person reviewed. The review answers `confirm_with`, whose token is keyed to your own credential and binds exactly who it goes to, from which sender, at which revision and how many; the API refuses the write when any of it changed, and the tool answers with a fresh review instead of retrying. A scheduled send then goes only to the people that were approved, from the approved sender (anyone who opts out meanwhile is still left out). A campaign that has started reviews the people it still has to reach.
- Lifting an unsubscribe or a complaint, and erasing an email audience, segment, template or contact, need the person's own yes through a client that asks (or the studio page): the agent's word never does it, on any connection, `asked` mode included. A bounced or hand-added address can still come off with the reviewed row.
- Voices: the studio tool's text now says what Create does. `voice` takes one of the picked voices by name or key (`voices` lists them), or any other voice by its exact id; a name outside the picked voices is refused with the list, and no voice is searched for by name. Planning with a named voice no longer waits on a voice-library search.
- Revising a made film or a piece that wasn't made keeps its locked voice unless you pass `voice` (the original piece is named, so the voice stays the one it was, even after a curated voice moves to another engine voice). Revising a silent clip carries no voice.

## 1.0.83

- Fixed: the studio can make again from clients that say they can ask the person and never show the question (a Claude Code cloud session followed in the Claude app). There, `make` sent its price question back as the call's result, the client waited on an answer nobody could give and ended the call after 230 seconds, and nothing was ever made, with or without `accepted_price_credits`. Now, on such a call, the price the agent passes is the go-ahead: show the person the plan and its price, and once they agree call `make` with `accepted_price_credits` at or above the plan's price; it is made at once and no question is sent. `email_send` with `confirm_recipients` (the campaign's recipient count) goes the same way, and so does taking a bounced or hand-added address off the suppression list with `confirm_email`. When the agent passes none, the question goes back as before.
- Changed for clients that answer through the call's result (Claude Code among them): with the go-ahead passed by the agent, no form is shown any more. To keep the form as the only yes, set `CONTEXTSTREAM_GO_AHEAD=asked` (a local binary) or send `X-ContextStream-Go-Ahead: asked` (a hosted connection); a spend ceiling (`CONTEXTSTREAM_MAX_SPEND_CREDITS`, `X-ContextStream-Max-Spend-Credits`) still holds whatever is accepted.
- Unchanged for clients that show a form in the middle of a call: the person is asked first, whatever the agent passes, and their no wins. That question now waits at most 45 seconds, not 300 (also the ContextAgents form): less than a client gives the call. With no answer, the agent's go-ahead carries the call when it passed one; otherwise nothing is made, sent or changed, and the answer says the person gave no answer in time and how to go on. A local client is then told the question was withdrawn (`notifications/cancelled`).
- Off the suppression list: on a client that can ask, the agent's `confirm_email` is taken only for a bounced or hand-added address. Someone who unsubscribed or complained (or any other reason) comes off only when the client asks the person and they say yes.
- A studio request that got no answer in time no longer says "ContextStudio could not be reached": it says this request got no answer and that the studio's other actions may still answer.
- Tools the API defines for your account (none is defined for any account today): a command hint pattern as long as the API's own is now used (up to 8192 characters; patterns over 512 were dropped without a word, so `pnpm test`, `npx eslint`, `npx tsc --noEmit` and `uv run pytest` were never routed); a call can be kept on this machine by a variable the run's description names in `local_if_set` (when the session sets one, no stream is opened, nothing is sent and the assistant is told to run the command itself; the names are only looked up locally); and a tool's version line is read past a banner such as Gradle's rule of dashes. No new data is sent.
- Linux: the three Linux binaries now start on glibc 2.28 and newer (RHEL 8, Debian 10, Ubuntu 20.04 and later). 1.0.82 needed glibc 2.39 and stopped with "version `GLIBC_2.39' not found" on Debian 12, Ubuntu 22.04, RHEL 9 and Amazon Linux 2023. They are built with cargo-zigbuild against glibc 2.28, and a release refuses a binary that needs a newer one.
- Behind a TLS-inspecting proxy (a corporate laptop, a cloud agent VM): calls to ContextStream now also trust the certificate authorities in the Linux system store, and on every platform the PEM files named by `SSL_CERT_FILE` and `SSL_CERT_DIR`, beside the roots bundled into the binary. Loading is bounded (16 MiB per file, 32 MiB, 1,024 files and 1,024 certificates in all); a file that cannot be used is skipped with one warning, and the bundled roots always stay. On macOS and Windows, set `SSL_CERT_FILE` to your proxy's CA file; the Keychain and the Windows certificate store are not read. The binary's own update and release checks keep trusting only its bundled roots.
- Setup on a file system that refuses chmod (virtiofs, 9p, a Windows drive under WSL, NFS with root_squash): config writes no longer stop with "Operation not permitted" when the file is already private. A file that holds an API key is never written where it would stay readable by others: setup then stops and says the location cannot keep the file private. An existing config that holds a key, and its backup, are made private (0600); a restore after uninstall gives a shared config back its own mode.
- Antigravity: `contextstream-mcp setup --yes` also detects Antigravity by a non-empty `/opt/antigravity` directory, so a fresh Antigravity cloud VM is configured without `--editors=antigravity`.
- This release also carries what was merged after 1.0.82 went out and is described under 1.0.82 below: the delivery changes (fair admission at the owner limits, bounded pins, an evicted unshown frame claimed again and shown once, hosted reports more than 10 minutes apart collecting inline) and live progress from the hooks for Codex sessions.

## 1.0.82

- Codex: live progress from the hooks now reaches Codex sessions (still off unless you turn it on). Setup wrote one hook for Codex, before a tool call, and everything the hooks do for a session's runs starts from the answers of `init` and `progress`, which only a hook after a tool call sees. A Codex session that reported once and then built or tested for more than six minutes read as stalled, and one that ended or died was left to stall for an hour before it was given up.
  - With `CONTEXTSTREAM_RUN_PROGRESS_AUTO=on` (or `CONTEXTSTREAM_RUN_PROGRESS_SIGNS=on`) in the environment it runs in, `contextstream-mcp setup` and `update-hooks` also write `contextstream-mcp hook run-progress` under `PostToolUse` and `Stop` in `~/.codex/hooks.json`. Codex runs a hook only after you approve it: run `/hooks` in Codex CLI, approve both, and reload the session. Setup says which ones wait on every update, and `doctor` warns until Codex has them, because Codex skips an unapproved hook without a word.
  - A Codex session then gets what a Claude Code session gets: a run it reported is kept alive while its process lives, waits when the turn ends, and ends within seconds of the process by a fixed sentence; a session that reports nothing gets its own run after two minutes of work; a run reported without a project is offered the session's. The hook Codex already ran before a tool call notes the tool call for it; its command is unchanged, so its approval stands.
  - `hook run-progress` does live progress and nothing else: it prints nothing (Codex refuses output an event does not list) and never touches the network. With both switches off the next `update-hooks` takes the two hooks out, and `uninstall` always does. Your own Codex hooks are never touched, and a hook that is already as it would be written stays where it is, so an approval is not lost to an update.
  - Built against Codex 0.169, which hands a hook the tool as `mcp__contextstream__<tool>`, its arguments and the MCP result with `structuredContent`, as Claude Code does.

- Live progress from the hooks (`CONTEXTSTREAM_RUN_PROGRESS_AUTO=on`; still off unless you turn it on): a session that works without reporting is now shown. Until now a run started by itself only when a ticket was taken up, so a session whose assistant never called `progress` and took no ticket was on no floor at all, however long it worked. Now, once such a session has worked for two minutes of a turn with no run, the hooks start the session's own: the workspace and project `init` resolved, the agent and run key a `progress` report that names no run would use, and the title "Working in" with the project's name. It is kept alive, shows the kind of work in the hooks' fixed sentences from its first tool call, waits when the turn ends and ends with the session or its process, like every run the hooks keep.
  - The two minutes are your assistant's: a run's title is set when it starts, so a report that comes first keeps its own title, and the hooks then start nothing. A later report that names no run lands on the session's own run and makes it the assistant's; work reported on a ticket or under a `run_key`, or a ticket taken up, ends it with "The session reported its work as another run."
  - At most one such run per MCP connection, and none once the assistant has reported or a ticket was taken up. Nothing starts without a workspace (the one `init` resolved, else the folder's). `CONTEXTSTREAM_RUN_PROGRESS_SESSION_AFTER_SECS` sets the span (0 to 3600 seconds).
  - A run your assistant reported without a project (a session opened from a parent folder, a report the server had no project for) is now shown in the session's project: the signals the hooks send for it carry the project `init` resolved, else the folder's, when that project is in the run's workspace. A project the report named is never replaced. The project is offered with one signal: if the API refuses it (a project your key may not write), it is not offered again and the run stays alive as it was reported.
  - What is sent is in [Live run progress from the hooks](docs/data-handling.md#live-run-progress-from-the-hooks). No hook registration changes: the hooks read `init`'s answer as before.

- Reports minutes apart refresh stale delivery offers and claim them within one five-second budget. If time runs out with a known offer, the report names the client’s `get` call. A 404 stays silent; after the cooldown, the next spaced report can pick up deliveries if the routes have come online.

- A terminal report returns any messages or answers this session already claimed for that run but has not shown. They can still be replied to or declined; finishing starts no delivery read or claim.
- A nonterminal `progress` report or `progress(action="get")` on your own run can return a person's answer in a `[PERSON ANSWER]` block or a message in a `[PERSON MESSAGE]` block. The call that shows the words claims the delivery. After acting, use `progress(action="reply", delivery_id="...", note="what I did")`; the person sees the note. To decline, pass `action="decline"`, the `delivery_id`, a `reason` and an optional `note`. A delivery grants no new permissions.
- A mid-run hook can show a pointer to the delivery and the `get` call that reads it. In local Claude Code, a waiting report can suggest the background command `contextstream-mcp await-answer --run-id=<id> --workspace-id=<id>`. It prints a pointer on arrival (exit 0), times out after four hours by default (124), or exits with 1 if another waiter holds the run, no credentials are available, the credential is not a person’s full API key, or no workspace is supplied or linked. Neither the hook nor the waiter claims anything. Run `contextstream-mcp update-rules --scope=all --only-configured` to install the new guidance.
- The gateway keeps at most 32 delivery owners per credential and 256 overall. At 32 it replaces only the
  least recently used unpinned owner of the same credential. At 256 it chooses the credentials with the most slots
  among those that can spare one, then evicts their least recently used unpinned owner. Only a claim in flight or
  a frame not yet shown pins an owner, a frame for at most five minutes after its claim returns; claim tokens and
  idle report evidence (which expires after 10 minutes) never pin. One credential pins at most eight owners;
  past that, only its own new owners and claims wait. Reports still succeed, and a paused report or `get` says
  “Deliveries are paused for this session; read again later.” The wait is bounded: a claim takes at most two
  five-second requests, so with no new claims every pin ends within about five minutes and ten seconds of the last claim.
  A credential's new claims extend only its own pause; another credential is paused only while at least 32
  credentials each hold eight pins.
- A frame that stops pinning can be evicted before it is shown. Its claim stays with the API, and the binding
  file marks it unshown (no text or token): when a read lists it again, the session claims it under the same
  attempt and shows it once, also across replicas that share the directory. The current API lists it again when
  the claim's lease lapses, within an hour.
- Hosted reports more than 10 minutes apart: the session's slot expires after 10 idle minutes, and such a report
  used to start only a read. It now reads and claims inline, within its five-second budget, when the run is the
  session's own: its default or ticket run, whose key the gateway derives from the caller and the session, or a
  run named by its ownership record on disk. Local sessions are unchanged.
- Only personal, full API keys participate. While the API answers 404, progress works as before: no delivery, claim, binding file or wake advice; the deliveries probe backs off for ten minutes.
- Studio and other raw reads keep their previous network error when a response body stalls. Deliveries still distinguish a timeout so a lost claim response can be recovered.
- Lost-token recovery first reads the run’s deliveries and reuses the original attempt only when the read supports it. An absent delivery or newer claim returns `no_owned_claim` without re-claiming.
- Local claim recovery uses `contextstream/deliveries` under the platform state directory (local data directory if unavailable); set `CONTEXTSTREAM_DELIVERY_STATE_DIR` to override it. On the HTTP gateway, deliveries are off unless that directory is explicitly configured. Its files contain IDs, ownership digests, claim counts, timestamps and whether a claimed delivery was shown yet; tokens and message text stay in memory. Waiter locks use `contextstream/waiters` under the platform state directory; hook pointers use `~/.contextstream/mid-run-notices/`.

## 1.0.81

- Claude Code and Codex: the prompt hook no longer repeats its standing guidance with every prompt. In a session, the workflow steps, the default line, your preferences, lessons, recent decisions and the coaching block are shown in full once and then again every ten minutes; a prompt in between gets one line that says the guidance was shown and still applies. A line that is new (a new decision, a preference that changed, a rule just learned) is always shown at once, with its heading. A coordination notice is shown in full once; after that, one line counts the notices that are still unacknowledged and names the ids that acknowledge them, and a notice still unacknowledged after 30 minutes is shown in full again. A notice with new words is always shown in full, also when it is about an item you were already shown, such as a reply from another session: a reply is never held back as "shown earlier". Nothing is acknowledged for you. When a session starts, resumes or is compacted, the next prompt is full again, notices included. What belongs to one prompt still comes with every prompt: the save, handoff and resume guidance chosen from your words, `[INSTRUCT]` entries, the ContextAgents call and the credit notice. To get everything with every prompt as before, set `CONTEXTSTREAM_HOOK_STANDING_REPEAT_SECS=0` in the environment your editor starts with. `CONTEXTSTREAM_HOOK_NOTICE_REPEAT_SECS=0` makes only the notices repeat in full with every prompt. Both take a number of seconds (defaults 600 and 1800). A prompt without a session id, and editors other than Claude Code and Codex, get everything with every prompt as before.
- New: a connection can refuse the agent's own word as a go-ahead: `CONTEXTSTREAM_GO_AHEAD=asked` for a local binary, the header `X-ContextStream-Go-Ahead: asked` on a hosted connection (any value turns it on; only `0`, `false`, `no` and `off` say off). With it, a go-ahead counts only when the person was asked through the client and said yes. The studio's `make` takes no `accepted_price_credits`, `email_send` no `confirm_recipients` and the suppression list's `remove` no `confirm_email` when the person could not be asked or gave no answer; a priced agent `run` goes only under the person's own auto-accept cap, and one metered per model call or automatic does not go; the `delete` tool, which never asks, deletes nothing. Each answers in plain words and nothing is spent, sent or changed. A free agent run and everything that only reads, creates or edits are unchanged. ContextStudio's recording machines will set it beside the spend ceiling, since a recorded session's go-ahead is typed by a script: a recorded session never emails anyone or spends on its own word.

## 1.0.80

- New: `studio` reads email sequences with `email_sequences`, where the API offers them. A sequence is emails on delays, started for a person by a trigger and ended by an exit. Without a `sequence_id` it lists the sequences with where each stands and its totals; with one, it shows that sequence's people, its emails in order and their numbers within a window (`days`, 30 by default, 1 to 365); with `sequence_id` and `step`, it reads that email's text. It is read only: only GET is ever sent, and nothing here changes or sends anything. The API decides who it is offered to (a 403 is one plain refusal) and what a state means. A field the answer does not carry is said as "not answered", never as zero or "none", and "This is the text being sent now." is said only when the API answers the email as published and its sequence as running.
- New, and off unless it is turned on: a working session reads as working in live progress.
  - The hosted server can keep a session's run alive from the session's own tool calls. It is off unless the operator names workspaces in `CONTEXTSTREAM_RUN_PROGRESS_SIGNS_WORKSPACES`; a list with anything in it that is not a workspace id names none. In a named workspace a tool call counts as a sign of life for that session's own default run, at most once a minute, and only under a key or sign-in the API has said whose it is.
  - Hooks can do the same on your machine (`CONTEXTSTREAM_RUN_PROGRESS_SIGNS=on`, off as shipped): after real tool calls they signal the runs your assistant reported, and nothing else. This now also works with a local (stdio) server, and stops for a run whose session reconnected.
  - Each caller's runs are its own. On the hosted server a session's reports are told apart by its session id or connection header together with the caller: your API key, or, when you are signed in, your account. Two people who send the same session id report as two sessions with a run and an agent each.
  - What the hosted server asks the API, only in a named workspace: signs are sent only under a key or sign-in for which the API answered who it belongs to (`GET /auth/me`). The hosted server asks that when you connect, as it did before, and once more after a report of yours was recorded under a key or sign-in it has no such answer for (at most once a minute). No other answer of the API counts, and a refusal ends it. It keeps two digests (of the key or token, and of the account id) for ten minutes, or, for a key or sign-in a run was reported under, for as long as that run can get a sign (four hours); never the key, the token or the id. Signs are counted by account: sixty a minute in a workspace, whatever keys and sessions the account uses.
- Sessions that are open across this release change once, whatever the settings:
  - With an API key on Mcp-Session-Id, a progress report now carries an agent id and a run key bound to the caller, so the next report of an open session starts a new run, once. On the stateless contract a key's requests are unchanged.
  - The agent such a session is shown as changes with it when the agent has no configured name (the four characters after the client name, and its id). A run it had open on a ticket under the old key is left behind unless the next report names it by `run_id`; a run left behind is shown as lost after an hour.
  - The same happens once for signed-in sessions on either contract. Before this release, signed-in sessions on the stateless contract all reported as one agent ("Claude Code") on one run per workspace; each now has its own: `init` answers with the session part and agent the reports will use, a stateless report that names no run first reads the workspace's open runs (one GET), and a report with no session header is keyed by the caller.
  - A signed-in session whose folder is called `agent-<name>` no longer reports as the agent `<name>`: for a signed-in caller the agent is named by the `X-ContextStream-Agent-Name` header or by the session. Under an API key the folder names the agent as before.
- Known limit of the signs of life: on Mcp-Session-Id, after a client replaced its access token (hourly when signed in), the session gets no sign until its next progress report. The stateless contract (Claude Code) is not affected.
- New: a connection can hold itself to a spend ceiling, the most one call may spend in credits, whatever the person or the agent accepts: `CONTEXTSTREAM_MAX_SPEND_CREDITS` for a local binary, the header `X-ContextStream-Max-Spend-Credits` on a hosted connection (the gateway never takes one from its own environment). Unset, there is none; set to anything but a whole number of credits, it is 0. With one, the studio's `make` makes nothing priced above it and does not ask the person a price it may not spend; an agent `run` priced above it, metered per model call (no price to hold it to) or automatic does not run. Each answers in plain words and nothing is charged. ContextStudio's recording machines will set it on the MCP their recorded session uses (ContextStudio's side lands after this release): 0 for every film that is not a making, the accepted plan's own upper price for one that is, because a client that cannot show the studio's price form makes on the agent's own `accepted_price_credits`.

## 1.0.79

- Fixed: `init` through the hosted server created an empty project for a fresh clone of a repository that already had one. A cloud runner names a clone `<owner>-<repo>` (`contextstream-contextcode`), the hosted server cannot read the folder, and no project is called that, so the folder matched nothing and a project named after it was created; the session then searched an empty index and saved to the wrong project. Three changes:
  - A folder named `<owner>-<repo>` resolves to the one project in the workspace whose repository that is, ahead of a project that only shares the folder's name and has no repository. When two projects hold the repository, `init` leaves the choice to the API, which names both.
  - `init` no longer lets the API create a project for a folder this server cannot read (the hosted server, or a path that is not on this machine) when it was given neither `project_id` nor `repository_url`. The session gets no project, and the answer says so under `[SCOPE_RESOLUTION]` (and in `scope_resolution` of the structured result): the `git remote get-url origin` command to run, the `init(..., repository_url=...)` call to make with its output, near-name projects to pick from, and `skip_project_creation=false` for a folder that really is a new project. This applies to every init the server sends, including the one `context` makes for a session that was not initialized. A folder this server can read is unchanged.
  - The hosted server no longer reads a Git remote from its own disk when a caller's `folder_path` happens to exist there.
- Rules: the "Initialize once" step now prescribes `init(folder_path, workspace_id, repository_url="<git remote get-url origin>")`. It used to prescribe `project_id="<id>"`, which a fresh clone has no value for (its rules carry a workspace id and a project name), so agents left it out or sent the placeholder. The checkout's own Git remote is what an agent can always fill in, and it finds the project from any clone on any machine. The rules do not gain a project id line: a rules file is committed, copied into new repositories and kept after a project is merged away, and an id in it would be sent as an explicit choice that outranks the checkout's repository. `init`'s descriptions of `repository_url`, `folder_path` and `skip_project_creation` say when to pass each. Installed rules files keep working as they are; `contextstream-mcp update-rules` refreshes them.
- A project with no repository on record (made by hand, by an older client, or by a hosted `init` before this release) links itself the first time a session names its repository. With a current API: `init` with `repository_url` adopts the one such project named after the repository (`contextcode`, or `contextstream-contextcode` as a hosted `init` used to name it) and records the remote on it; `init` with `project_id` and `repository_url` records the remote on the project named, whatever it is called. After that every clone resolves by repository, with or without the remote in the call. The `[SCOPE_RESOLUTION]` answer for an unmatched folder gives both calls, and an `init` that names a project for an unreadable folder without a remote is told the one call that links it.
- Dependencies: `quinn-udp` in the lockfile moves from 0.5.14 to 0.5.16 for the advisory RUSTSEC-2026-0538. It is only reqwest's optional HTTP/3 dependency and is not compiled into any build, so nothing changes in the binaries.

## 1.0.78

- Fixed: live progress from the hooks (`CONTEXTSTREAM_RUN_PROGRESS_AUTO=on`) did nothing in Claude Code as 1.0.77 installed it. The hooks learn a session's runs from the answers of `progress` and `entity`, and the hook registration setup wrote did not name those tools. Setup now builds that registration from the list the hooks read. `contextstream-mcp update` (or `update-hooks`) brings an existing install up to it and says when it changed the registrations. Live progress from the hooks stays off unless you turn it on.
- Claude Code through the hosted server: each session is now its own agent in live progress. Claude Code tells a hosted server nothing about a session, so every session of one API key was one agent, on every machine. Setup adds one line to Claude Code's hosted ContextStream entry, `"headersHelper": "contextstream-mcp hook mcp-headers"` (with the binary's path). Claude Code runs that command when it connects; it prints one header, `X-ContextStream-Client-Session`, with a random id. Nothing of the machine, the user, the folder or the key is in it, and the server never uses it without your key. `contextstream-mcp update` adds the line to an existing install; until then nothing changes for it. If the command is missing or fails, Claude Code connects as before. `CONTEXTSTREAM_RUN_PROGRESS=off` makes it print no header, and a `headersHelper` of your own is left alone. See `docs/data-handling.md`.
- A session that reconnects keeps its agent where Claude Code names the session's process to the command: the id made for that process is kept in `~/.contextstream/mcp-connections/` (one small file per session process, removed a week after its last use). On Windows the process is not named, nothing is kept, and a reconnect shows as another agent. Not run on Windows.
- In a project folder whose trust dialog was never accepted (a headless run in a fresh checkout), Claude Code does not run the command of a project's `.mcp.json`. It says so in one line on standard error and connects as before; accept the folder's trust dialog once.
- `progress`: a report that names no run (no `ticket_id`, no `run_key`) goes to the one run the session has open, when it has exactly one, and the answer says so. A question asked after taking up a ticket no longer opens a second run. With no open run, or several, it goes to the session's default run as before. Through the hosted server this applies to sessions that are told apart (above) and costs one read of the workspace's open runs for such a report.
- With live progress from the hooks on, through the hosted server: a report that names no run lands on the run the hooks started when the session took up the ticket (the server sends it there by the run's id), and the model's own last word on that run stands; moving the ticket on or the turn's end no longer reopens or re-ends it. The structured answer of `progress` carries the same notes as its text, so a client that shows the structured answer also says where a report went.
- Other editors' configuration is unchanged.

## 1.0.77

- New, and off by default: live progress from the hooks, without the model having to remember. You turn it on for yourself with `CONTEXTSTREAM_RUN_PROGRESS_AUTO=on` in the environment your editor starts with. Until you do, the hooks write no state, start no process and send nothing, and live progress is only what your assistant reports with the `progress` tool, as in 1.0.76.
- With it on, ContextStream's hooks keep a session's live runs honest. A run that is open is signalled every 30 s for as long as the session's process is alive, so a session that works for a long time between reports no longer reads as stalled; this also covers sessions on the hosted gateway, which has no local server to do it. When the session ends, a subagent ends or the session's process is gone, its open runs end as `stopped` with a fixed sentence ("The session ended without a final report."); a crashed session's run ends within about half a minute. When the assistant's turn ends the run waits on a person, and the next prompt or tool call says working again. Tool-call hooks never touch the network: one detached process per session sends the signals and leaves with its session.
- With it on, a run also starts by itself when a session sets a ticket to `in_progress` with `entity(kind="ticket", ...)`. It carries the ticket's id and its own title, status `working`, and nothing your assistant wrote. It needs a 1.0.77 server (local or the hosted gateway), whose `init` result says who the session is. `CONTEXTSTREAM_RUN_PROGRESS=off` turns all live progress off, the `progress` tool and the hooks, whatever the other switch says. `docs/data-handling.md` lists exactly what is sent, when, who sees it and the controls.
- With it on, when the model has reported no step for ten minutes, the hooks report one of seven fixed sentences by the kind of tool in use ("Editing files", "Running a command", ...). No file name, command, prompt text or MCP server name can reach it.
- Each session is its own agent. Without a configured agent name, a run's agent is the client's name and four characters of the session part ("Claude Code 3fa9"), with an id of its own, so two sessions on one machine are told apart; before, every session was "claude-code". A subagent's own run is "Claude Code 3fa9 · Explore". A name set with `CONTEXTSTREAM_AGENT_NAME` is used as it is. No folder, user or host name is sent.
- `init`'s result carries `run_progress` (`session`, `agent`) and every `progress` answer carries `session` and `run_key`: the hooks read them so their signals land on the run the tool reports on, under the same agent.
- Rules: the "Live Progress" block gains one sentence about the hooks. Installed rules files keep working as they are; `contextstream-mcp update-rules` refreshes them.
- Windows, with it on: the session's process cannot be watched there, so a crashed session is shown as stalled and later as lost, not as ended.

## 1.0.76

- Live progress: a new `progress` tool lets your agent say what it is doing so people can watch it live in ContextStream: the step it is on, its checklist, a real percentage, links it opened (PR, preview, deploy), when it is blocked or needs a person, and how it ended, with an honest summary. `progress(step="...", plan=[...])` reports (the action is `report` when left out), `get` reads one run and `list` the runs in the workspace, filtered by ticket, loop or `active`. Without a `run_key`, one MCP session working one ticket is one run. A local server keeps a reported run alive in the background (a request every 30 seconds that carries no step text) until the run is reported finished, the process exits, or four hours pass without a report; the hosted gateway runs no timer. A server that does not have live progress yet, or cannot be reached, is answered with a short "not recorded" result, never an error, so the agent carries on. `CONTEXTSTREAM_RUN_PROGRESS=off` turns reporting off; see the data-handling doc.
- Plan loops: tickets can ride a loop. `session(action="attach_ticket", loop_id=..., ticket_id=...)` attaches a ticket (or `create={...}` makes one in the loop's project), on the loop or on one of its steps with `step_id`; `detach_ticket` takes it off; `loop_tickets` (also on `session_read`) lists them with their station, assignee and newest run. `loop_status` shows the loop's tickets and a health that needs attention when the API sends them. Two new refusals are explained in plain words: `ticket_in_another_loop` and `step_has_open_tickets`.
- Plan loops: `start_loop` takes `channel` (`coflow`, `contextstream` or `both`, the default) for where the loop's own events are announced, so a loop can stay out of Coflow.
- Tickets: `entity(kind="ticket")` assignees may be agents (`{"entity_type": "agent", "handle": "cinder", "name": "Cinder"}`), and a ticket's summary shows a name when it has no email or handle. "Not saved: assignees" is said only when the API answers without them.
- Rules: the generated rules gain a short "Live Progress" block that says when to call `progress`. Installed rules files keep working as they are. Until they are refreshed, `context()` on a local server shows `[RULES_NOTICE] Rules content drifted` and `doctor` reports "managed ContextStream rules are stale"; `contextstream-mcp update` refreshes them by itself, and `contextstream-mcp update-rules` does it alone.
- Hooks: a `progress` call made before `context()` in a turn is not counted as a missed `context()` call, and it does not count as a state change.
- Studio: `status`, `result` and `library` give `studio_url`, the page where a person watches and shares a finished making in the studio. It is not a signed download link; those are still given only on request.
- Studio email: `email_draft` asks for the person's request in their own words, with only the facts they stated (the studio's writer does its own research), passes `audience_id` only when the person named one, and draft, revise and suggestion calls wait up to 110 seconds instead of 30.

## 1.0.75

- Windows hooks: Claude Code runs a hook command with Git Bash on Windows, or with PowerShell when Git Bash is not installed, and ContextStream's hooks were written for only one of them. PowerShell reads `"C:\...\contextstream-mcp.exe" hook stop` as a string followed by `hook` (ParserError), and Git Bash rejects the `& "..."` form, so every hook could fail and block tool calls. Each Claude Code hook on Windows is now in exec form: `command` is the executable and `args` its arguments (`hook`, the hook name, the marker), which Claude Code 2.1.139 and later starts directly with no shell, also when the path has spaces. macOS and Linux keep their shell command. Cursor, whose desktop app runs hooks through PowerShell on Windows, now calls the path with `&` in single quotes.
- Hook repair: `update-hooks` (which `contextstream-mcp update` runs) recognises every ContextStream hook an earlier release or a hand repair wrote, including the PowerShell `&` form, the Bash-quoted form, the doubled backslashes 1.0.71 and earlier wrote on Windows and unquoted forward-slash paths, and replaces them with exactly one entry per event; your own hooks are kept and a second run changes nothing. `update-rules` repairs Claude Code, Cursor and Windsurf hooks the same way when their file holds ContextStream hooks that are not exactly the current set, and leaves any other hook file as it is. `doctor` reports Windows hooks in an older form, with `update-hooks` as the fix.

## 1.0.74

- Plan loops: the `session` tool can run a saved plan as a loop with review gates: `start_loop`, `loop_status`, `advance_loop`, `resolve_gate` (approve, request changes with a note, or abort), `abort_loop`, `resume_loop` and `list_loops`. The server keeps no loop state: every action calls the ContextStream API with your own key, the API answers `plan_version_conflict` when the plan changed under a running loop (resume it), and resolving a gate the same way twice changes nothing. `loop_status` and `list_loops` are also on `session_read`.

## 1.0.73

- Release builds: the six release binaries now build side by side on one builder. The Windows build's cargo-xwin cache was shared by all six with a lock, so each binary waited for the one before it. The binaries themselves are built as in 1.0.72; this version changes no behaviour.
- Dependencies: rustix 1.1.6 (RUSTSEC-2026-0486: its xattr functions marked unwritten bytes as initialized when given a zero-length buffer).
- Tests: the ingest-lease test takes the `HOME` lock the other tests take, and three hash-manifest tests remove their fixture best effort, so the release gate no longer fails when tests run side by side on many cores.

## 1.0.72

- Codex hooks on Windows: `setup`, `update-hooks`, and `doctor --repair` write a `commandWindows` override in `~/.codex/hooks.json` that launches `contextstream-mcp.exe` cleanly in both PowerShell and Command Prompt—including install paths with spaces, apostrophes, shell metacharacters, and `\\?\` prefixes—fixing PowerShell's `Unexpected token 'hook'` failure on bare quoted executable paths. Updates keep the `commandWindows` override in place, migrate 1.0.71 entries and local workarounds while preserving other hooks, and note when to run `/hooks` in Codex CLI to approve the updated hook and reload the session.
- `doctor`: for Codex, `doctor` now runs the effective hook command through the platform shell with sample `PreToolUse` JSON on standard input and checks exit status, JSON output shape, configured timeout, and `~/.codex/config.toml` `[hooks.state]`/`codex_hooks` trust status without writing to disk.
- `instruct`: read-only calls (`get`, `stats`) and empty `ack` calls made without a `session_id` (such as stateless HTTP connections in Codex or calls before `init`/`context`) return an empty non-error result (`scope_status: "missing_session"`) with guidance instead of a validation error; mutating and verification actions still require `session_id`.
- Hosted tools: on Unix, when a command passed to `contextstream-mcp run` is not taken by a hosted tool, it now runs locally with `bash -c` instead of `sh -c` so bash syntax behaves the same locally and remotely (reporting clearly if `bash` is not installed); Windows continues to use `cmd /C`.
- Claude Code: `SessionStart` omits a lesson from "Lessons from Past Mistakes" when its title was already printed under "Standing rules", avoiding duplicate standing lessons at session start, resume, or after compaction.

## 1.0.71

- Claude Code: when a session starts, resumes or comes back from a compaction, the SessionStart hook also shows the rules that hold on every turn: the `[COACHING]` block of rules you gave or taught your agent, and the `[PREFERENCE]` and `[LESSONS_WARNING]` lines the prompt hook shows, each once. Before, after a compaction they came back only with the next prompt, and the `[COACHING]` block was never shown at session start.

## 1.0.70

- Coaching rules: `session(action="add_coached_rule", rule_text="...")` stores a rule you give your agent, in your own words (up to 500 characters; `scope="project"` ties it to one project), and `session(action="list_coached_rules")` lists the rules your agent is coached on, where each came from and where it holds. A `[COACHING]` block in `context()` is kept ahead of general context when the response is trimmed to its budget.
- `context()` keeps the `[COACHING]` block in its default, condensed answer; it was dropped there before, so a rule you gave your agent reached it only through the editor hook.
- Hosted tools: a checkout with no `origin` is named to the service by a digest of the ids of its first commits (before its first commit, of its folder path) instead of the digest of the empty string, so repositories without an origin no longer look like one, and a copy made without the remote is still the same repository. Only the digest is sent (see the data-handling doc).

## 1.0.69

- Hosted tools: the first non-empty line a tool's `--version` prints (standard output, else standard error) is cleaned before it is sent with the description of your environment: any word that looks like a path (it contains a slash or a backslash, or starts with `~`) is left out; your user name, your home folder's name and your computer's name are replaced by `<redacted>` wherever they stand as whole words, in any letter case (names of fewer than three characters are not replaced); spaces are collapsed; and what is left is cut to 200 characters. A tool whose line has nothing left is reported as unknown, and the rest of the description is unchanged. This replaces 1.0.68, which sent the line as the tool printed it. `CONTEXTSTREAM_HOSTED_ENV=off` still sends none of it.

## 1.0.68

- Hosted tools: a command run with `contextstream-mcp run` says its output is taken when it ends, so the service may hold it until it has decided the result, and every streamed call describes the local environment so the service can tell whether it can reproduce it: operating system and CPU architecture names, CPU count, whether the process runs as root, the time zone's name, and the first line of `<tool> --version` for each tool the service names (found only in your own PATH folders outside the repository, run directly for at most two seconds; a version manager that picks versions by folder may run). Nothing else about your variables, paths or files is sent; a tool's version line is sent as the tool prints it, cut to 200 characters, so it can contain whatever the tool puts there, such as an install path. `CONTEXTSTREAM_HOSTED_ENV=off` sends none of it.

## 1.0.67

- Codex hooks: each hook now answers in the shape Codex accepts. Codex refuses a field its event does not list, so the PostCompact hook, which printed a top-level `additionalContext`, failed on every compaction with "hook returned invalid PostCompact hook JSON output". For Codex the PostCompact hook now prints nothing and fetches nothing (Codex runs SessionStart with source `compact` before the next turn, which restores the saved state); a package check's `ask` reaches the model as context, because Codex refuses `ask`; and a shell command is not handed to `run` for Codex, which takes a changed input only together with an `allow`. Claude Code and the other editors get the output they got before.

## 1.0.66

- Hosted tools: the call to a tool that answers over a stream is made as soon as the repository is identified and carries only its folder name and a digest of its origin; the description of your changes is prepared meanwhile and goes over the stream as before. A checkout with no changes builds no scratch tree.

## 1.0.65

- Hosted tools: a tool the service defines for your account is listed with the others and run by the service when called. The server reads the account's tool definitions from the API when a session starts and again after five minutes of use; where there are none, nothing is listed and nothing else changes. `CONTEXTSTREAM_HOSTED_TOOLS=off` lists none and reads no definitions.
- Hosted tools: such a tool may ask for a snapshot of your checkout's changes: the tree id of your last commit, the name, mode and hash of each changed path, and the content of the changed files; a file of the last commit is sent only when the service says it lacks it. Untracked files that .gitignore excludes, untracked node_modules and Cargo target folders, paths listed in .contextignore or .contextstream/ignore, and uncommitted changes to files that look like credentials are never sent. Off until such a tool exists; `CONTEXTSTREAM_CHECKOUT_SNAPSHOT=off` turns it off.
- Hosted tools: such a tool may answer a call over a WebSocket stream: it is sent a description of your checkout's changes (see the data-handling doc), reports progress while it runs, and when it does not run the call you are told to run it yourself; `CONTEXTSTREAM_HOSTED_TOOLS=off` turns the whole thing off.
- Claude Code: when a tool your account has lists the shell commands it takes, a matching shell command is shown and run as `contextstream-mcp run --tool <name> -- '<your command>'`, which sends it there (with the description of your checkout's changes) or, when the tool does not take it, runs it right here as you typed it. Claude Code asks about the changed command like any other; an allow rule for the original does not cover it. `CONTEXTSTREAM_HOSTED_TOOLS=off` leaves every command as it is.

## 1.0.64

- `update` refreshes editor rules and hooks only with the version it just installed, and run in your home folder it no longer writes project rules there (which replaced the global rules in ~/.claude/CLAUDE.md with a project header).

## 1.0.63

- Rules: a machine's ContextStream rules stay where they are. `update` no longer puts the block back into a global rules file left without it, which made sessions in a set-up project load it twice. `CONTEXTSTREAM_PROJECT_RULES=header` moves them back. Each rules write says which form it gave a project's file and why.
- Search: files in a checkout that lives under a folder named build, dist, docs or similar are no longer treated as build output (they were left unrefreshed, hidden, or ranked as noise).

## 1.0.62

- Rules: in a set-up project, Claude Code, Codex and Gemini CLI read the ContextStream rules once. The full rules stay in the editor's global rules file (`~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md`). The project's file holds only its workspace and project when every editor on the machine that reads it loads that global file; otherwise it keeps the full rules as before. `CONTEXTSTREAM_PROJECT_RULES=full` keeps the full rules in the project's file, for a committed file read by teammates who haven't run setup. Codex, which cuts a project's AGENTS.md at 32 KiB, now reads a project's own instructions after the ContextStream header.

## 1.0.61

- `memory`: a doc id the API doesn't know is refused as naming nothing by `get_doc`, `update_doc` and `delete_doc`, with the same message a title that matches nothing gets (No docs found matching `doc_id` "<id>", and `memory(action="list_docs")` to see the available ids), instead of a bare "HTTP error (404)". A doc title that matches nothing now names `doc_id` too.
- `coordination`: `reply`, `dismiss` and `ack` on a notice that isn't this session's say so, and how to list this session's notices. A reply to a notice whose share named no sending session names `notice_id`. A reply longer than 2,000 characters is refused before it is sent, naming `message`. `project_id` now says that a share needs one.
- Studio: a finished rehearsal reads as one. `status` reports `held_credits` 0 and `rehearsal: true`, and says the making holds nothing, charges 0 and keeps no placeholders, so no files come back; each placeholder piece reads "Made as a rehearsal placeholder, which isn't kept" instead of "Deleted". `result` says the same. Real makes are unchanged.

## 1.0.60

- `memory`: a task, todo, diagram, node or event id the API doesn't know is refused as naming nothing, with the same message a title that matches nothing gets (for example "No tasks found matching `task_id` ...", and which list action shows the available ids), instead of a bare "HTTP error (404): Not found".
- `coordination` (share): when a share can't find its project, the error now says why. Either this session has no project (scope lasts only within the session that called `init`), so pass the `project_id` the share is about or call `init` with `folder_path` in this session; or the `workspace_id` you passed isn't this session's, so pass the `project_id` the share is about. It used to say only "call init(...) first", which misled sessions whose `init` ran elsewhere.
- Studio: a connection may ask for its makes to be rehearsals: the header `X-ContextStream-Studio-Rehearsal: 1` on the hosted gateway, or `CONTEXTSTREAM_STUDIO_REHEARSAL=1` for a local binary. It is off unless one of them says on, and the header wins. A rehearsal's `make` is made by Create on its staging engine with placeholder media and charged 0 credits; the answer says so, and its structured result has `held_credits` 0 and `rehearsal: true`. A connection that doesn't ask makes as before.

## 1.0.59

- Hosted gateway: a session served by mcp.contextstream.io is never told to update the MCP (no `[VERSION_NOTICE]` or `[VERSION]` line from `init`, `context` or setup), since a hosted user has no binary to update. When the gateway itself is behind the latest release, it logs one warning per newer version for its operators instead. A server you run yourself (stdio or local) still tells you when a newer version is out.

## 1.0.58

- `instruct`: a call without `session_id` reads this connection's own session (the one `init` or `context` started). With no session yet, the error says to pass the `session_id` that `init` or `context` returned. `session_id` is no longer required in the schema.
- `project_read` with no `action` reads the project it names (`get`), or lists projects when it names none.
- Hosted gateway: telemetry and the failure log label a call with the action its tool's schema lists (`none` when absent, `unknown` when not listed), never the text the caller typed; a refused call also carries `error_argument`, the declared argument its error names.

## 1.0.57

- Studio: `result` no longer puts signed download links in what the agent sees. By default it names each made file by its kind and size under its ContextStudio library item and id, says that download links are made on request, and signs no link: the text and the structured result carry no URL, no `url` or expiry fields and no ResourceLink. `links: true`, for when the person asks for a download link, returns the result as before. The inline image is unchanged (#495).
- Ids: tools take the start of a record's id (8 or more hex characters), as reports quote them. A read or an edit opens the one record of the caller's own whose id starts with it; a removal, or several matches, needs the whole id, and a not-found error lists the whole ids it could be. This covers `get_plan`, `memory` doc and task lookups, `entity` get and update, lesson updates and `coordination` get, ack, reply and dismiss.
- `coordination`: `inbox` accepts `limit` sent as a string (`"6"`). On the hosted gateway a share names the caller's session (the `session_id` already passed to `context` or `init`), so replies to it reach that session. A refused reply says to ack the notice and answer the sender with `share(to=<their agent name>)`.

## 1.0.56

- Billing: a request the API refuses with `402 PAYMENT_REQUIRED` (a subscription past due beyond its grace period) now answers `[ERROR] Payment required:` with the API's own message and a link to manage billing. Before, every 402 read as "[CREDITS_EXHAUSTED] You've run out of credits" with upgrade paths, even for a subscriber on the top plan. Other 402s are unchanged.
- Telemetry: a failed call's class comes from the error itself: `payment_required`, `credits_exhausted` or `missing_credentials` instead of `other`.
- Ingest: a payment refusal halts the project as a denial does, instead of being retried as a transient error.

## 1.0.55

- Memory, in personal account mode: `update_doc` and `delete_doc`, the todo lookups (`get_todo`, `update_todo`, `delete_todo`, `complete_todo`) and the diagram lookups (`get_diagram`, `update_diagram`, `delete_diagram`) find a team item by its exact title. Before, they searched personal items only and answered "No doc title has every word of ..." for a team doc that `get_doc` found. Creates and lists keep the personal default, and a personal and a team item with the same title are both offered as candidates (#492).
- Shared work items (`entity`) on the hosted gateway: when the connection's `X-ContextStream-Project-Id` names a project of another workspace, or one that no longer exists, lists and lookups by title leave it out and cover the whole workspace. The answer starts with a note saying the connection's project was ignored and why. Before, they answered "No tickets found." with nothing saying why. A configured default project gets the same note (#493).

## 1.0.54

- `answer`: a call that selects exactly one workspace and at most one project now also sends them as the current scope, so "this workspace" and "this project" resolve to the requested scope. Before, such a call was asked which workspace or project it meant, with no candidates to choose from (#388).

## 1.0.53

- `entity` accepts `action` and `kind` with stray spaces (`" list"`, `" ticket"`), and its errors no longer repeat them (#490).
- Hosted gateway usage records: a refused call is recorded with its reason (an unknown action or kind, a reference that matched nothing, a scope that could not be resolved, a negative count or an invalid value) instead of a general validation error. A call answered with an error result is recorded as a failed call, with the API's HTTP status when the API refused it, and `entity` reads are recorded as `list:<kind>` and `get:<kind>` (#490).

## 1.0.52

- Search: a search that names another workspace takes nothing from this session's checkout unless the checkout belongs to that workspace. It sends no checkout scope, uses no uncommitted files or local index, and adds no local text matches from this folder, so passing a linked workspace's `workspace_id`, as the [LINKED_WORKSPACES] footer suggests, searches only that workspace (#487).
- Memory: a doc read from a linked workspace keeps its "From: <workspace>" label in its details, in the candidates of a lookup by title and in the footer (#486).
- Session recall shows a linked workspace's team docs, labeled "(from <workspace>)" (#486).

## 1.0.51

- Shared work items (`entity`) on the hosted gateway use the connection's workspace and project (`X-ContextStream-Workspace-Id`, `X-ContextStream-Project-Id`), as the other tools do. Before, with only the header, lists came back empty, a new ticket was filed in the account's default workspace, and `get` by title said it found nothing (#488).
- A call that names another workspace no longer takes the default project of the session or the connection (#488).
- `entity` `get` and `update` by title find resolved, closed and cancelled tickets and incidents, and a title given in another word order, with punctuation or with extra spaces. A reference that looks like part of an id says an id must be given whole (#489).

## 1.0.50

- Search: a search that names a workspace searches that workspace. The session's own project, or the project its folder maps to, no longer narrows a search of another workspace, so passing a linked workspace's `workspace_id`, as the [LINKED_WORKSPACES] footer suggests, searches that workspace (#487).
- Shared knowledge: a link change is honoured on the next call. Memory search and recall no longer replay an answer read under the old link, and an answer read through a link to another workspace is never cached, so a link removed anywhere (another process, the hosted gateway, the web app) stops showing that workspace's knowledge at once (#487).

## 1.0.49

- ContextStudio (`studio`): recorded explainers. An explainer of a CLI, an MCP server, a coding agent or a terminal workflow is recorded from real sessions on a fresh machine started for the making, never drawn.
  - The plan says so ("Recorded on a fresh machine: Claude Code 2.1.x with the ContextStream MCP, in <project>."). When it still needs something (which repository, how a tool is installed), it lists the questions under `questions` and isn't made until the person's agent answers them and plans again with the answers as context.
  - `status` names the session being recorded ("Recording beat 2 of 4: Claude Code plans a film. 1 of 4 recorded.") and then the narration, the cut and the result ("Recorded in 3 sessions on a fresh machine.").
- Memory: a doc from a linked workspace names its workspace in memory search ("[doc/general · from Product]"), in doc lists ("[general · from Product]") and in its detail ("From: Product (a linked workspace; read only)") (#486).
- Sharing or unsharing a workspace drops the searches a running process cached under the old link, so an answer read under the old link is not replayed (#487).
- Graph: an analysis whose answer says the graph is not built says "[GRAPH NOT BUILT]" at once, instead of "none found" (#484).
- Search: rows the server could not check against a regex are counted apart from matches and marked "[related, not checked against the regex]" (#364).

## 1.0.48

- Shared knowledge between workspaces:
  - `workspace` `sharing`, `share` and `unshare` (`workspace_read` reads `sharing` too): see a workspace's links, link it with another workspace by id or exact name (both ways by default, or `direction` `share` or `use`, with `include_code`), and remove a link. Answers name what changed, who can open what and who may change it.
  - Memory search, decisions and session recall show hits from linked workspaces labeled with their workspace ("from Product"). A [LINKED_WORKSPACES] footer names the linked workspaces that were read, how many hits each gave, which were not read, and their ids to search one fully.
  - Code search adds the best code hits of linked workspaces whose links include code, each naming its workspace and project, under [LINKED_WORKSPACES]. Structured output carries `linked_results` and `linked_workspaces`; an API without them reads as before.
  - Reading a workspace linked to this one is no longer flagged as a scope mistake. Writing into it still is, unless the user asked.
  - The rules gain a "Linked workspaces (shared knowledge)" section.

## 1.0.47

- ContextStudio (`studio`):
  - `voice` takes any voice by name (e.g. Josh) or id, on `plan` and `revise`, for any piece that speaks: a film, an explainer, a voice-over, a podcast intro or outro. Create finds it and locks it: every piece that speaks is said in it.
  - The plan shows the locked voice ("Voice: Josh - Conversational Agent (locked)"), and a result names the voice each piece was said in, with its id.
  - A name that fits several voices, or none, isn't planned: the answer lists the voices it could be.
  - A new `voices` action lists and searches the voices to pass: the curated ones by key, the studio's own ElevenLabs voices and the shared library's by id.
- Writes and the network:
  - A write whose answer was lost says so, and an unkeyed create is not sent again (#477). A keyed write gets its answer back after an edge 502 or a cut-off body (#477).
  - A timeout says the seconds waited over all its attempts, and a timed-out request is tried once more, not three times (#478).
  - Over stdio, ping, tools/list and initialize are answered while a tool call waits on the API (#478).
  - A 200 that says it failed, isn't the API, or is empty no longer reads as saved (#420).
  - Creates the API does not key are never resent blindly (#483), and a project delete refused while files are still being taken in is asked again (#474).
  - A JSON-RPC batch holds at most 20 messages (#421). Stored text can't forge notice lines or result rows, and control bytes never reach a client (#419).
- Security and indexing:
  - `chart` and `async_job` check the caller's access to the workspace before acting under the service token, and a caller's mistake is an error that says what to change (#439).
  - Committed service-account keys, terraform state, secret manifests and kubeconfigs are no longer uploaded, and a credential under an ordinary name is withheld by its content; files an older release indexed are read again once so the check can withhold them (#425).
  - `skill import` refuses a credential file, as `media index` does (#469).
  - Latin-1, Windows-1252 and UTF-16 text is indexed instead of silently left out (#448). An indexable file uploads whole, so exhaustive search sees all of it (#432).
  - Indexing a project named by id and path is no longer refused because the session's project is another one, and an index asked for while one runs says it joins that run (#455).
  - A watcher stops once its ~/.contextstream directory is gone (#457).
- Graph: an unbuilt graph, a graph being built and an analysis still running each say so instead of "none found", usages finds Python callers, and circular_dependencies, unused_code and complexity_metrics name what they count (#467, #468, #472, #479, #480).
- `async_job`: a job no runner has started says so instead of "pending" (#438). `chart`'s render text gives the values, their unit and the worst series (#440).
- Telemetry: a hosted tool call names the person who made it, not only the workspace's owner.
- Lists page alike: projects, project files, workspaces, entities, reminders, plans, skills, memory events and nodes, transcripts and index history take limit and offset, say where a page sits, and say when a page is past the end (#381, #390, #391, #411, #441, #442, #451, #452, #454, #459, #460, #462, #465).
- Tools show their data and say what they did:
  - project get, overview, statistics and files; workspace index_settings; session user_context; integration summary (#429, #430, #435, #441, #466);
  - integration and vcs reads for a provider that is not connected say so (#458, #471);
  - a misspelled argument is refused with the one meant, and an argument a tool doesn't have is named under its answer (#423, #470);
  - an unknown project_id is left out of every read, and said (#449);
  - list_nodes refuses a status it can't filter by, and brief_update names a wrongly shaped section (#437, #456);
  - a doc keeps its body and place in context and memory search (#416); context() labels knowledge nodes by type (#414);
  - list_events and create_event agree on the event type, session delta reports the changes since the given time, and a snapshot captured without session_id belongs to the session init started (#389, #395, #410);
  - reminders narrow by keywords and priority and can be deleted; list_tasks sends its date filters and keeps a task's blocked reason (#412, #413, #426);
  - a superseding node is titled by its new content; a finished plan nobody closed is no longer the "Latest actionable plan" (#415, #428);
  - get_lessons and decisions say "at least" for a partial count (#452, #461);
  - search no longer panics on a hit past the end of a shorter file, and an empty or partial answer is not replayed from the warm cache; a memory write changes the caller's search cache keys and drops the cached project overview (#443, #453, #463, #464);
  - the project list is fetched in parallel and reused for a few seconds, and target_project resolves names in a workspace of thousands of projects (#450);
  - skill import refuses empty content and unknown formats, and names what it created (#399).
- The CLI ends one-shot commands with a message and exit 1 when stdout can't be written, not a panic (#422). The release SBOM lists the crates the binaries are built from (#431).

## 1.0.46

- Indexing:
  - A new session no longer re-uploads an unchanged checkout. The checkout guard stopped hashing config.json, which every session re-stamped (#365).
  - The first complete scan reconciles the index, so files deleted while the manifest was lost leave it (#373).
  - One scan per project runs across processes, so setup and the bridge stop sending every file twice (#339).
  - `index` while another process is indexing says so and doesn't fail (#348).
- Files over 5 MiB that a scan leaves out are named, in the scan and in `project(action="index_status")`, instead of "Project indexed" (#340, #367).
- `memory_read`:
  - takes the same action spellings as `memory`;
  - a bare query searches;
  - a wrong action says what to call instead.
  This fixes a customer's failed call on 2026-10-30.
- Tools now show their data instead of only a count or nothing:
  - memory timeline, summary, get_node and get_diagram;
  - decision_trace and decision_action;
  - vcs lists, session smart_search and integration status;
  - instruct get, coordination inbox/list and capsule audit;
  - entity get and capture_plan;
  - help editor_rules;
  - media status and list (which also say why a file failed);
  - capsule share text (#362, #375–#377, #393, #394, #396–#398, #403, #404, #407).
- Search:
  - Memory search no longer narrows to a node type guessed from the query (#408).
  - Fuzzy and vector search fall back instead of answering nothing (#374).
  - Exhaustive rows keep their line numbers (#382).
- Arguments are checked:
  - Values outside an advertised enum or range are refused with the list (#350).
  - A workspace_id or project_id that isn't an id is refused instead of falling back to the default workspace, in init, project and answer (#351, #353, #372).
  - An unreadable checkout config is named (#387).
- Skills, lessons and docs:
  - Skill export takes a name, run shows the instructions, and create refuses a name in use (#358–#360).
  - supersede_lesson works, and get_lessons pages (#356, #357).
  - get_doc shows a large doc in parts (#384, #385).
  - [LESSONS_WARNING] lines show the stored severity, most severe first (#380).
- Capsules: by-id calls reach their workspace's region (#361), and capped share links document their viewing window (#344, #345).
- Graph analysis of a graph that was never built says so, instead of "no cycles" (#370).
- Protocol:
  - an unknown tool is -32602;
  - "jsonrpc" must be "2.0";
  - a null-id request is answered (#368).
- CLI:
  - an unparseable API URL is an error, not a panic, and a refused TLS certificate is named (#369);
  - `setup --yes` without a key refuses up front (#379);
  - `-q` keeps `update --check` silent (#354);
  - workspace lists page (#381);
  - update-rules no longer misreads a tag inside a sentence (#366).
- `help(action="tools")` lists this session's tools (#352). A refused API key reads the same everywhere (#386). Answer says what to use when it can't answer (#388). list_events finds events by their type (#410). supersede_node and import_batch send the scope the API reads (#405, #406). A Grep on the project root counts as broad however the path is spelled (#371). The data-handling doc names the right purge action (#401).

## 1.0.45

- `search(mode="exhaustive")` with no project in scope no longer fails. With one project in the workspace it searches
  that project and says so; with several it lists them with ids and says to pass `project_id` or run `init`; with
  none it says to index a folder or use `mode="keyword"`. Failed tool calls now record a short error class and the
  JSON-RPC code in tool telemetry, never the message.
- `initialize` answers the client's MCP revision when it is supported (2025-11-25, 2025-06-18, 2025-03-26,
  2024-11-05), otherwise the newest, and 2025-03-26 JSON-RPC batches are received on stdio and HTTP (#316).
- A person's own index or ingest asks the server even while credits are held, so the answer is typed instead of a
  silent skip (#337).
- Each batch of a scan says how big the checkout is, or that more follows, so a large index no longer reads
  "completed" between scans (#326).
- `verify-key` respects `-q`, and `verify-key`, `setup --yes`, `link`, `update --check` and
  `configure --account-learning` status say what a refused key or an unreachable server means; the status command
  exits 1 when it could not check (#338, #343).
- `doctor` without `--repair` and `verify-key` write no installation state (#341).
- Listing projects for a workspace that doesn't exist or that you can't access says so, instead of "No projects
  found", and names the real create action; a workspace id that isn't a UUID is refused (#342).
- `exclude` never overwrites a `.contextignore` it can't read, keeps CRLF line endings, names the path in errors, and
  refuses empty, comment and duplicate patterns (#349).

## 1.0.44

- Studio email, on the team's own Resend account, where Create offers it (#332, #335). `email_draft` writes a
  campaign in the team's brand from one prompt and sends nothing. `email_preview` gives a link that shows it in
  Gmail, Outlook and Apple Mail on desktop, tablet and phone, light and dark, with images on or off. Also
  `email_audiences`, `email_campaigns`, `email_revise` (in plain words), `email_duplicate`, `email_test` (to your
  own address or Resend's test addresses), `email_contacts`, `email_unsubscribes`, `email_report` and
  `email_cancel`. `email_send` goes only with the person's go: the client asks them, or the agent passes the
  recipient count they agreed to. Erasing a contact can't be undone, so it runs only through `delete`
  (`studio.email_contact_erase`). The tool never asks for or accepts a Resend key.
- Ingest stops resending when the account is out of credits (#234). Indexing for that project pauses, edits stay
  queued on the machine, the person is told once where to add credits, and indexing resumes by itself when they
  do.
- The acceleration calls (tool telemetry, warm cache, jobs, archive, analytics) send the API forwarder secret when
  they reach the API on loopback, so they work again beside the hosted gateway (#235).
- Each batch of a scan tells the server how big the scan is (#326, client half).
- `doctor` judges hooks that run `contextstream-mcp` from the PATH by the PATH (#331).

## 1.0.43

- ContextAgents start on their own when a workspace turns on automatic runs for MCP (`auto_run.mcp`, off by
  default). Claude Code, Codex and other clients start the fitting agent, such as Dependency Upgrader, Security
  Audit or Release Notes, in the background without being asked. A request that says not to starts nothing,
  and an automatic run shows no price.
- Tools are ready for directory review (#330, #334). Reads and writes are separate tools for every client, and
  every tool has a title and read-only and destructive annotations. Irreversible actions moved into one
  `delete` tool; an old action name is refused with the exact `delete` call to make instead.
- Gemini app: read-only tools, so it no longer asks Allow on nearly every call (#315), and its client is no
  longer taken for the Gemini CLI (#317).
- Hosted gateway: `/mcp` serves its own OAuth protected-resource metadata (#329), a stateless connection counts
  as ready (#328), and a refused key also fails `server/discover` and `tools/list` (#252, #303).
- Antigravity: the public plugin repository is generated from setup's code, and its hooks claim a connection
  only where there is a key (#331).
- Search and tools: paging follows the server's next offset and totals (#324); `project_read` no longer offers
  `recent_changes` (#325); `index_status` of an index being built gives its counts (#326).
- Setup and CLI: uninstall leaves a person's own `.aider.conf.yml` as it was (#322, #327), `update` output is
  shorter (#302), a share named for an agent reaches it (#301), unknown config values are reported, and
  `CONTEXTSTREAM_ACCOUNT_MODE` can no longer stop the server (#319).

## 1.0.42

- Antigravity uses ContextStream. Setup and `update` install a ContextStream plugin in
  `~/.gemini/config/plugins/contextstream/`: compact rules, an on-demand skill, and hooks that ground each
  session and nudge local searches toward ContextStream search. `doctor` checks the plugin and
  `doctor --repair` installs it (#321).
- Gemini: tool schemas no longer advertise boolean `additionalProperties`, which Gemini rejects, and a
  Gemini `init` matches folders but never creates a project.
- Coordination: a share that names an agent says who got it, MCP agents carry their handle, notice
  actions name their workspace, and a harness task notification is not the session's task (#301, #309, #310).
- Setup, update, uninstall and doctor: a re-run with the same flags is quiet (#298); update refreshes
  hooks once (#302); a missing helper binary is flagged and update installs atomically (#296); uninstall
  removes what setup created (#307, #308, #322); rules keep the person's text first (#323) and one
  Windsurf front matter block (#297); setup-written rules files stay out of the index (#285, #312);
  usage metadata and notices are disclosed with an opt-out (#290).
- Gateway and client: OAuth discovery is public and consistent (#299, #300); a refused credential fails
  `initialize` like a missing one (#252, #303); failed tool calls are `isError` results (#280); with the
  network down a call fails in about half a second (#320).
- Search and tools: no 0% rows (#289), clear paging (#313), a checked absence is one short answer (#283),
  and many clearer error messages (#284, #286, #287, #292-#295, #304, #305, #311).

## 1.0.41

- Coordination notices reach long-running and headless sessions mid-run. Claude Code, Antigravity and
  Codex hooks show a new notice at the next tool call, exactly once, without waiting on the network.
  A share can name its recipient (`to`), and scratch or temp folders no longer create projects.
- Setup, configure and doctor fixes retested since 1.0.40, including:
  - `--dry-run` previews project files and hooks during first-time setup, with duplicates removed;
  - leaving the `configure` menu without acting no longer rewrites hooks (#257);
  - `-q/--quiet` and `--dry-run` wording;
  - `CONTEXTSTREAM_HOOK_ENABLED=false` is honoured by every editor lifecycle hook;
  - clearer network and error messages, and `exclude --path` parsing.
  - Issues: #243 #248 #249 #252 #253 #255 #257 #261 #262 #264 #270 #276.

## 1.0.40

- Setup keeps what you set before:
  - re-running `setup` without `--editors` keeps the editors configured earlier (#239, #240);
  - `setup --account-only` works on accounts with several workspaces and defers installation
    state until the account is chosen (#254);
  - `setup` saves the validated `CONTEXTSTREAM_API_KEY`.
- Project linking:
  - `link` on a healthy linked project shows the project's details, with no contradictory
    fallback text (#258);
  - a linked monorepo subpackage resolves before the enclosing git root (#244).
- `doctor` infers the linked project scope when run read-only, and its deep project learning
  status matches setup's (#242).
- The `coordination` tool's `share` resolves the session's scope and validates `project_id`
  (#259).

## 1.0.39

- Setup wizard and `configure` deep project learning improvements:
  - Interactive `setup` checks `/users/me/learning-consent` after sign-in: when consent is
    already active (`enabled && !requires_reconsent`), setup skips the prompt, never opens the
    browser, and shows a single quiet status line (`Deep project learning: on`).
  - First-time accounts are asked once; declining is remembered per account locally in
    `~/.contextstream/account-learning.json` so later `setup` and `update` runs stay quiet and
    show one subtle hint line instead. When consent terms change (`requires_reconsent`), setup
    asks once per updated version and follows the same rule.
  - `contextstream-mcp configure` is now documented in `--help` and accepts
    `--account-learning [status|on|off]` (alias `--deep-learning`) to inspect state, open the
    signed-in privacy page (or print the URL when headless), or withdraw consent. Human consent
    remains strictly browser-only.
- Setup project rules and repair guidance:
  - Fixed `write_project_rules` skipping `AGENTS.md` when Windsurf project rules were present,
    which left `codex`, `opencode`, `muse`, `copilot-cli`, and peer `AGENTS.md` clients missing
    project rules at the end of setup; raised the saved client-selection cap so all selectable
    editors persist.
  - Shortened setup repair guidance to `contextstream-mcp doctor --repair`, with `doctor --repair`
    defaulting safely to `all` in linked project folders and `global` elsewhere when `--scope`
    is omitted.

## 1.0.38

- ContextAgents settings from the `agents` tool. All agents are on by default; an owner or
  admin chooses which stay on:
  - `settings`: a checklist grouped by kind of work ("Code and repositories", "Files and
    data", ...), with how many are on, what each agent does, what it may read and change in
    plain words, which need review, who can change them, and why nothing can run when that
    is so.
  - `choose`: the person ticks the agents to keep on in a form their client shows
    (elicitation): a multi-select for 2025-11-25 and later clients and stateless 2026-07-28
    calls, one checkbox per agent for earlier ones, everything on already ticked. A client
    without forms gets the checklist and the call to make. `agents=[ids]`, `"all"` or
    `"none"` sets exactly that set without a form.
  - `enable` / `disable`: an agent id or name, a list in `agents`, or `all`. Only the agents
    named change; each answer ends with the call that undoes it.
  - Members and viewers get a read-only answer that names the owner and admins.
  - Changes go through the settings API in one write (`PUT /workspaces/{id}/tasks/agents/consent`);
    against an API without it, one write per agent.
  - New access an agent asks for is never granted by turning agents on together: only
    `enable` naming that agent grants it, and the answer says what it may now do.
- A workspace with agents but none on lists `agents` with how to turn them on, so an owner
  or admin can from the session; one without agents still lists nothing.

## 1.0.37

- ContextStudio: one tool, `studio`, listed for people ContextStream Create offers
  one-prompt making to (plan, make, status, result, revise, stop, library, brand,
  products). Plans spend nothing; a making spends at most its plan's price and only with
  the person's go-ahead, asked through elicitation where the client can ask.
- Tool calls on stdio can report `notifications/progress` and ask the person
  (`elicitation/create` for initialize-era clients; an `input_required` result with
  `inputRequests` and `requestState` for stateless 2026-07-28 clients such as Claude
  Code, also over HTTP). A reader task routes the client's answers mid-call.
- Tool results can carry `resource_link` content; image and resource content items
  serialize `mimeType` on every transport.
- The hosted gateway serves `/studio`, a ContextStudio connector with only the `studio`
  tool and its own protected-resource metadata (`read:studio`, `write:studio`).
- `studio` waits stay under two minutes on stdio (Claude Code backgrounds a longer call)
  and under 45 s on the hosted gateway; a stateless client's one `tools/list` reads the
  ContextStudio offer once more after a failed read, and `server/discover` prefetches it.

## 1.0.36

- A refused first action no longer uses up the session's activation report
  (#227). Setup calls such as `init` do not count as a first action, but the
  session used to be marked as reported by one, so the first real action was
  never reported. The report is now sent after the first real tool call, and
  it is sent again if it was not accepted.
- Search through a second checkout of a project no longer returns text from
  files that checkout's ignore rules exclude (#190). A file that another
  checkout had indexed before `.contextstream/ignore` listed it could still
  show its current text in `semantic` and `hybrid` results. Those hits are now
  dropped, `pattern` mode skips excluded paths too, and a result saved before
  you add a rule is not shown again afterwards. If an ignore file cannot be
  read, that checkout's hits are dropped rather than shown.
- Search output is more accurate:
  - A keyword row names the line it shows and keeps an anchor that already
    matches. Rows for the same file and line appear once, not once per
    language label or path form (#224).
  - A hit in a minified or build file (`.min.js`, `dist/`, `build/`) is no
    longer reported as not found. `exhaustive` and `keyword` never drop a row
    because of its path, and other modes keep a row the server confirmed
    contains the text (#222).
  - An exact-text page from the server is shown as the server gave it, with no
    extra local rows. An empty page now says what was established
    (incomplete, matches on another page, or none) instead of "did not meet
    the relevance threshold" (#218).
  - When a `project_id` is replaced while the scope is resolved, the text
    opens with a `[SCOPE_MISMATCH]` line, not only the structured result
    (#213).
- On a hosted connection, `vcs` and `capsule` use the workspace and project
  the session already has, from `init` or from the request headers (#189).
  `vcs list_repos` and `capsule list` used to fail with "workspace_id is
  required" straight after a successful `init`. The `vcs` error now says to
  run `init` or pass `workspace_id`.
- `doctor --repair` lists the git hook repairs it makes, including restoring a
  hook's execute bit, and says "No managed changes were needed" only when it
  did nothing (#191). A dry run shows the execute bit it would restore.
- The local sync no longer walks into a folder that has its own `.git` below
  the project root: another clone, a linked worktree or a submodule. Git skips
  those folders, but the sync used to upload their files as extra files of the
  project (#229).
- Updated two dependencies, `uuid` (1.29.0) and `open` (5.4.5).

## 1.0.35

- The agents tool is `agents` (ContextStream Agents), and its texts no longer
  say Slipstream, which was the prototype's name. `slipstream`, the tool's name
  since 1.0.30, still works for every call and is never listed, so clients and
  saved prompts that call it keep working. A search for it with `tool_search`
  finds `agents`.
- The auto-accept cap is `CONTEXTSTREAM_AGENTS_AUTO_ACCEPT_MAX_CREDITS` on
  stdio and the `X-ContextStream-Agents-Auto-Accept-Max-Credits` header on a
  hosted connection. The `SLIPSTREAM` names still work when the new ones are
  not set.
- A back-compat alias is listed nowhere: `tools/list`, router operations and
  `tool_search` each show a tool once, under its current name.

## 1.0.34

- Minified and generated bundles are exact-search only (API): their stored
  content is still searched by exact text, but they have no chunks or semantic
  vectors. A search hit from such a file ends with a short note, for example
  `(exact-search only: minified bundle)`, and `project(action="index_status")`
  gives their count per reason, for example `61 files are exact-search only (no
  semantic vectors): minified bundle: 56, bundle: 4, compiled Dart bundle: 1.`

## 1.0.33

- Exhaustive search is `git grep -F -n` on the project's indexed commit (API,
  ticket 83bfc089): every indexed file and line that contains the text, with
  its true line number, each row checked against the stored file, and nothing
  that lacks the text. It used to answer from BM25, which returned rows that
  did not contain the query with a top score of 1.0 "high" and chunk-start line
  numbers, and agents fell back to grep (#216).
  - The server's `literal_match` passes through, and its `statement` is shown
    as a `[LITERAL] ...` line: a zero result is a checked absence, not a
    ranking miss.
  - Confidence follows the server's literal check: a row without the text is
    never above "low", whatever its score; a row with the exact text is
    "high"; a case-insensitive, fragment or path match is at most "medium".
  - An exhaustive literal page keeps the server's path and line order (no
    client rerank or demotion).
  - The tool description, the `mode` reference, the session reminder and the
    subagent search protocol say what each mode guarantees, including that UI
    text filled in at runtime falls back to its longest fragment.

## 1.0.32

- Searching another project of the workspace from a session elsewhere returns
  repository-relative paths (#214). Results were rooted at that project's
  recorded folder, which belongs to whichever machine first indexed it and
  may no longer exist; agents could not read those paths and fell back to
  grep. The recorded folder is still the root when this session holds a
  checkout of the project or this process can read it.

## 1.0.31

- Search never tells an agent the index is stale or to grep. The API now
  keeps each project's default branch indexed from its GitHub remote, with no
  machine or checkout involved (contextstream API migration 854), and reports
  `index_trust.canonical.state` (`current`, `catching_up`, `unverified`).
  - Freshness follows that state, not the age of the last write: an index that
    holds the remote head is fresh however long ago the last push was, and one
    the server is syncing is not stale.
  - Default search output no longer carries `index_health`, `index_trust` or
    `ingested_at_max`; they appear with `CONTEXTSTREAM_DEBUG=1` and in
    `project(action="index_status")`. When the server confirms the index holds
    the remote head, search adds `index_source` (`repository`, `branch`,
    `head`, `current`).
  - No index recommendation names a path any more. A project's recorded path
    can belong to a machine that no longer exists; the
    `init(folder_path=...)` advice remains only for a folder this process has
    just read.
  - `project_index_state` is never rewritten to `stale` from an age.
  - A checkout on another branch or commit is not flagged `[INDEX_TRUST]` when
    the index follows the remote, and `[INDEX_CHECKOUT]` notes about other
    machines' checkout roots are dropped for such projects.
  - `project(action="index_status")` says which remote branch the index
    follows and whether it holds its head.
- Searching another project of the same workspace no longer raises
  `[SCOPE_MISMATCH]`: the server answers it from that project's current
  default branch, with no checkout or init. Across workspaces it still warns.

## 1.0.30

- Slipstream agents (#201, #202, #204): a `slipstream` tool hands one job to a
  ContextStream specialist agent that works with the workspace's context
  (review a pull request, write release notes, check docs against code, tend
  memory, write a repository guide, read an image, make a PDF, digest mail
  without sending). Actions: `find`, `run`, `get_run`, `list_runs`,
  `cancel_run`. A run is charged its price only when it succeeds.
  - It is listed only for a caller whose workspace's catalog answers with at
    least one agent turned on; otherwise (no agent on, the workspace not open
    to Slipstream, the API unreachable, no workspace known) it is not listed
    and costs no prompt. The answer is cached per caller and workspace for 5
    minutes (a refusal for 10; an unreachable catalog is read again after 30
    seconds and never hides one read before), and `find` and `run` refresh it.
  - The stdio server reads the catalog when a client initializes, advertises
    `tools.listChanged`, and sends `notifications/tools/list_changed` after a
    tool call that changes the listing (init into another workspace, an agent
    turned on or off). The hosted gateway lists it per request for the
    session's workspace or the connection's `X-ContextStream-Workspace-Id`.
  - Its description is written from the agents turned on: each one's id,
    price, required input and job, within 1,000 characters, then how to run
    one. The `input` parameter lists every agent's fields with their types and
    an example.
  - `run` takes the workspace and project from the session (a required
    `project_id` in an agent's input defaults to the session's project) and
    checks the input against the agent's schema before sending it. A priced
    agent answers with its price first and runs once the person accepts it
    (`accepted_price_credits`). An opt-in auto-accept cap starts runs priced at
    or below it without that step: `CONTEXTSTREAM_SLIPSTREAM_AUTO_ACCEPT_MAX_CREDITS`
    for the stdio server, the header
    `X-ContextStream-Slipstream-Auto-Accept-Max-Credits` on a hosted
    connection. Unset or `0` always asks, and the hosted gateway never takes a
    cap from its own environment.
  - Every run carries an idempotency key, the caller's or one derived from the
    caller, workspace, project, agent, input and session within a 10-minute
    window, so a retried call returns the task the first one started.
  - Answers lead with the summary, carry the task id on every line, then the
    cost; a run still working names the `get_run` call that waits for it (up
    to 25 seconds). A declined run suggests another agent only when the
    workspace's catalog has it.
- Package Bouncer (#203), an opt-in Claude Code and Cursor hook
  (`contextstream-mcp hook package-bouncer`): before an install runs, it checks
  every package the command names against its public registry (npm, pnpm,
  yarn, bun, npx, pip, uv, uvx, pipx, poetry and cargo, including
  `claude mcp add ... -- npx ...`). It denies a package the registry does not
  have, naming the popular package it looks like; asks before a barely
  downloaded lookalike of a popular package; and allows everything else,
  including any lookup that fails or takes longer than 3.5 seconds. Commands
  and projects that use a private registry are skipped.
  `CONTEXTSTREAM_PACKAGE_BOUNCER=off` turns it off. It is not installed by
  default; the README shows the entries.
- One tool is added (`slipstream`, listed per caller as above). No other
  tool, schema or description changes.

## 1.0.29

- Hosted gateway: the tenant home the API names on a response
  (`x-contextstream-tenant-home-region`) is relayed for every region the API
  can name, `us-virginia` and `us-oregon` included. It was parsed with the
  three-name vocabulary the edge uses to suggest a home for a new tenant, so
  the home of every tenant on those two regions was dropped and the edge never
  learned it: an Oregon-homed tenant's calls kept going to the default
  (Virginia) origin. The suggestion for new tenants is unchanged.
- `contextstream-mcp update` installs where the running binary lives when that
  directory is writable, verifies the binary that reports the new version
  wherever the installer put it, and never deletes a copy that already reports
  the new version. It used to install to `/usr/local/bin` only, fail without
  sudo, and then remove a fresh `~/.local/bin` install as stale.
- Setup keeps a project `.mcp.json` that carries an API key out of git: when
  the written entry has a key it adds the file to `.git/info/exclude` (local
  only, never `.gitignore`) unless git already tracks or ignores it.
- The Claude Code prompt hook sends the prompt (collapsed, at most 500
  characters) as `task_summary` and, once init has named one, the agent's
  ContextStream session as `coordination_session_id`, so the session checks in
  for live coordination on every turn and pending notices show on the next
  one. `CONTEXTSTREAM_COORDINATION_CHECKIN=false` keeps prompts out of the
  hook request.
- Background ingest stops re-sending files that did not change (68ec5d0).
  A background scan (the keep-warm lane and the watcher's full scans, when not
  forced) that finds the server's index generation moved while this checkout
  is unchanged now keeps its hash manifest, adopts the server's generation and
  sends nothing. It still repairs when the server shows files missing: an index
  state other than ready or indexing, or fewer indexed files than this
  checkout's committed manifest. Forced and hosted refreshes still re-send
  every file. Files the watcher or a hook uploaded asynchronously are recorded
  in the manifest when their jobs complete, so the next full scan does not send
  them again. The watcher sends only files whose content hash differs from the
  manifest; a save or touch that leaves the bytes unchanged sends nothing,
  deletions and renames are always sent, and read-only access events and
  metadata-only events (touch, chmod, xattr) no longer queue a flush.
- A complete forced or hosted refresh sends a v2 authoritative snapshot
  (#194). After every content batch has committed, the client sends one more
  request with no files that lists the paths this checkout holds (sorted,
  unique, SHA-256 over the server's v2 framing), with the checkout's
  `machine_id` and `git_branch`, so the server can drop rows of that checkout
  that are no longer on disk. Before, a forced refresh re-uploaded every file
  but never said which paths remained, so a stale row stayed searchable. It is
  sent only when the refresh is forced or hosted, the scan was complete,
  uncapped and deferred nothing, no file failed and no job is pending; a
  partial or failed scan never sends one. A server without v2 refuses it and
  deletes nothing. The result reports `authoritative_snapshot.sent` and, when
  false, `reason`. A hosted refresh that finds nothing changed returns before
  uploading and sends none.
- An ingest run asks for a graph build only when it changed the project (#199).
  It asks when it uploaded files, deleted paths, committed a batch or sent an
  authoritative snapshot; otherwise `graph_ingest` reports `not_required` and
  no build request is sent. Before, every run asked, including watch scans
  that uploaded and deleted nothing.
- The hosted gateway's CORS preflight answer is now pinned by a test against a
  fixture shared with the edge (#195). The layer itself is unchanged.
- Not in the binary: a development helper script (#197, #198).
- No tool is added or removed.

## 1.0.28

- A gateway that calls the ContextStream API directly can now present the API's
  forwarder secret. Set `CONTEXTSTREAM_API_FORWARDER_SECRET` and every request
  the client sends to the configured API URL (reads and writes, through any
  of the client's three request paths) carries it in the `x-contextmail-forwarder`
  header. Until now such a gateway, for example the one that runs beside an API
  color and calls the app on loopback, got `403 {"error":"forbidden"}` on every
  call, because the API's origin gate wants that header and only the edge
  adds it. The variable is opt-in: unset, empty or blank means no header and no
  change. The value is trimmed, read once when the first request is built, sent
  as a sensitive header (it is redacted in debug output) and never logged. A
  value that is not a legal header value is not sent and one warning names the
  variable, not the value. Nothing else reads it, so a gateway behind the edge,
  and every stdio install, needs no setting. Device login and sign-up requests
  do not carry the header (#192).
- Nothing else changed: no tool, schema or description differs from 1.0.27, and
  there are no dependency changes.

## 1.0.27

- Security: TLS trust. `rustls-webpki` 0.103.15 to 0.103.16
  (RUSTSEC-2026-0382) and `webpki-roots` 1.0.7 to 1.0.10 (RUSTSEC-2026-0381).
  The earlier versions can accept certificate paths through distrusted emSign
  intermediates whose private keys are now known, and the older root list
  includes `emSign ECC Root CA - G3`. Both crates are compiled into the binary
  through `reqwest`, so 1.0.26 carries the affected versions. Update with
  `contextstream-mcp update` (fe2ed5f).

- The hosted HTTP gateway now serves `answer`, `feed`, `vcs`, `capsule`,
  `chart` and `async_job` to every client. The gateway built its startup tool
  registry from a list of its own that never gained these six, while the
  per-request registries (a config override, the stateless transport) used
  the shared `build_registry`. `tools/list` was cached once per process under a
  key that did not say which registry built it, so whichever request came first
  decided the list until the next restart: a gateway could list the six and
  then answer `Unknown tool` when a session client called them, or not list
  them at all after a restart. The gateway now uses `build_registry`, and the
  cache key includes the registry's tool names.
- Local Git capture hooks run again in repositories that had no hook before
  setup. Up to 1.0.26, setup created a new `post-commit`, `pre-push`,
  `post-checkout` or `post-merge` hook with mode 0600, so Git skipped it and
  no commit, push, checkout or merge reached ContextStream. New managed hooks
  are now created 0755, and `setup`, `init`, `update`,
  `contextstream-mcp git-hooks` and `doctor --repair --scope project` restore
  the execute bit on a managed hook that lacks it (`doctor --repair` still
  needs a configured editor or `--editors`. It leaves a `.contextstream.bak`
  copy of a hook only when it rewrites the hook's content; a hook that lacked
  just its execute bit is not rewritten, so it gets no backup). `doctor` has a
  new `git_hooks` check that fails when a managed hook is not executable
  (#179).
- Search no longer returns every file twice after `project(action="ingest_local")`
  or the background refresh that `init` starts. The index also holds a
  file-level summary row for each file at line 0. When the same file (in the
  same project) also has a chunk row, the summary row is folded into it: the
  chunk row keeps the better rank and score, and the header count drops by
  one for each row folded. A file-level row with no chunk row is shown as
  `path (file-level match)` instead of `path:0`. When the API's `total`
  counts rows it did not return on a short last page (semantic search said
  "4 results" and showed 2), the header shows the rows actually returned
  (#183).
- `.contextstream/ignore` now excludes files from indexing, as the setup
  privacy screen and `docs/data-handling.md` have said. Until now ingest
  read only `.contextignore` and `.p4ignore`, so files excluded the documented
  way were uploaded and searchable. The file holds gitignore-style rules
  relative to the project root and applies as its own filter, like Plastic's
  `ignore.conf`, so no `!` rule in another ignore file can re-include what it
  excludes. Every ingest path honours it: setup's background index, `init`'s
  auto-index, `project(action="index"|"ingest_local")`, the hook drain and
  the file watcher. A file that an ignore rule now excludes but that an
  earlier index uploaded is dropped by the next complete index, as the
  Unity `Library/` files were in 1.0.26. Keyword search's local disk
  fallback (ripgrep or the built-in walker) applies the same ignore rules as
  ingest, so content excluded by `.contextignore`, `.contextstream/ignore`,
  `.p4ignore`, Plastic `ignore.conf` or the Unity root folders no longer
  reaches the agent through it. The setup screen and the docs name both
  files (#182).
- A `tools/call` whose own `arguments` is not an object is refused with
  JSON-RPC `-32602` (Invalid params) on stdio and over a legacy HTTP session,
  as the 1.0.26 notes said. Before, a legacy HTTP session got `-32603` and
  stdio got a tool result with `isError: true`. The refused shapes are a
  number, a boolean, an array and a string that is not a JSON object; the
  message names the tool and the type that was sent. Absent or `null`
  arguments still mean no arguments, and a JSON string that holds an object is
  still unwrapped, on those two transports. The stateless 2026-07-28 HTTP
  transport is unchanged: it already refused these with `-32602` and its own
  shorter message, and it also refuses `null` and a JSON string. Other
  argument errors keep their codes (#184).
- Search keeps the session's project on the hosted and HTTP transport (#180).
  With no folder pin and no local index (always the case on the gateway, which
  has no checkout on disk), a search without `project_id` queued a
  workspace-wide search ahead of the project that `init` or the
  `X-ContextStream-Project-Id` header resolved, so other projects' files
  could come back as if they were in the current checkout. Only known projects
  are candidates now. A project the read scope confirmed exists is never
  widened to the workspace when its search fails; the call returns an error
  that names the project and says the search was not widened. Team searches
  and an unconfirmed, possibly stale session project can still widen.
- A search served outside the session's project says so in the text, even in
  concise mode: `[SCOPE_WIDENED]` names where it ran, each row from another
  project is labelled `[other project <id>]`, and a row the API did not
  attribute is labelled `[project not reported]`. Result rows keep the API's
  `project_id`, and the structured result carries the notice as `scope_widened`.
- `scope_reliability.reason` no longer reports `scope_mismatch_reindexing`
  for a project whose canonical index is ready when the exact checkout cannot
  be attested (the gateway cannot read one); it reports
  `checkout_not_attested` with `scope_match: true`. A widened search reports
  `workspace_scope` or `other_project_scope`.
- Dependencies: `Cargo.lock` only, no `Cargo.toml` change. `tokio` 1.53.1 to
  1.54.1 (1.54.0 is yanked for a race in `tokio::time::Interval`,
  RUSTSEC-2026-0384; it was on `main` but in no release), `hyper` 1.11.1 to
  1.12.0, `serde_json` 1.0.151 to 1.0.154, `uuid` 1.27.0 to 1.28.0,
  `schemars` and `schemars_derive` 1.2.2 to 1.2.3, `sha2` 0.11.0 to 0.11.1,
  `libc` 0.2.190 to 0.2.191, `toml_edit` 0.25.15 to 0.25.17 with
  `toml_datetime`, `toml_parser` and `toml_writer`, and `want` 0.3.1 to 0.3.2
  (#185).
- Not in the binary: the GitHub Actions pin updates in the legacy workflows
  (#174) and a test-lock fix for the git hook tests (556546f).

## 1.0.26

- Agent writes are faster and safer to repeat. A write to plans, tasks, docs,
  memory events, decisions and nodes, lessons, todos, diagrams, reminders and
  the entity kinds (tickets, handoffs, incidents, releases, experiments,
  goals, key results, sprints, reviews, risks, backlog views, coordination
  items) now has a 10 second timeout (it was 30) and carries an
  `Idempotency-Key` that is the same on every retry of that write. A write
  that may already have reached the server (a timeout, a reset after the
  request was sent, or a 408, 500, 502 or 504 answer) is no longer retried,
  unless that same response says `x-contextstream-idempotency: 1`; a write that
  got no answer at all is retried only if the origin said so within the last
  120 seconds and no later write was answered without it.
  An answer marked `x-contextstream-idempotent-replay: 1` is never retried,
  because it only repeats the stored outcome. Connect failures before the
  request is sent, 429 and 503 are still retried, and reads keep their
  policy. Bulk event ingest and event distillation keep the general policy.
  There is no setting for the timeout or the retry rule (83eee4e, 7fc5c04,
  a471460).
- `session(action="capture_plan")` sends the plan and its tasks in one
  request, up to 100 tasks. When the API answers with the created tasks they
  are the linked tasks and no per-task call is made. A larger plan, or an API
  that does not create them, falls back to one request per task with at most 6
  in flight (`CONTEXTSTREAM_PLAN_TASK_CONCURRENCY`, 1 to 16, 1 means one at a
  time). Results and errors stay in step order, and a failed plan request is
  never followed by a second plan (83eee4e, a53a661).
- `memory(action="update_doc")` and `memory_update_doc` take `ops` instead of
  the whole document: `append`, `prepend`, `replace_section` (a heading, with
  or without its hashes; replaces the body up to the next heading of the same
  or a higher level; headings inside code fences are ignored; a missing or
  ambiguous heading is an error) and `str_replace` (exactly one match).
  `content` and `ops` cannot be sent together. The server has no precondition
  on a doc update, so a write that lands in the few milliseconds between the
  read and the update would be overwritten (83eee4e).
- A decision capture says when its conflict check did not finish. When the API
  answers before the check ran, `session(action="capture")` and
  `memory(action="create_decision")` add `[CONFLICT_CHECK_PENDING]` and set
  `operation_status.conflict_check` to `pending`; when the check was
  unavailable they add `[CONFLICT_CHECK_UNAVAILABLE]` and `unavailable`. Before
  this, both read as a capture with no conflicts (7fc5c04, a471460).
- Tools accept the argument shapes that MCP bridges send. Every tool's
  arguments are matched to its advertised schema before the handler reads
  them: an envelope key (`arguments`, `args`, `input` or `params`) that holds
  the arguments as an object or as a JSON string is unwrapped (a `tools/call`
  whose own `arguments` is not an object is still refused with `-32602`);
  camelCase and kebab-case keys move to the schema key (never over one that is
  present); `{"workspace": {"id": ...}}` and `{"project": {"id": ...}}` fill
  `workspace_id` and `project_id`; and
  values follow the property's type (booleans from `"true"`, `"false"`, 0 and
  1; integers and numbers from numeric strings; strings from scalars, from
  `{"id": ...}` or from a one-item array; arrays and objects from a JSON
  string). Ids are only moved between keys, never invented, and the API still
  checks every id. A value that still does not fit is refused as before, and
  the message now also names the tool and lists the fields whose type differs
  from the schema (it still quotes the offending value, as before). `init`
  trims `repository_url`, treats an empty one as
  absent, and sets aside one that is not a Git remote with a note and
  `repository_url_ignored` instead of failing (1bf2ede).
- `graph` reads the team's decisions as well as the code. `action="decisions"`
  with a file path or a code id as `target_id` lists the decisions, lessons and
  constraints that refer to that code, how each refers to it, then its tasks,
  notes and docs; with `node_id` it lists the related decisions.
  `action="related"` without `relation_types` shows what links to any
  knowledge node, plan, task, note, doc, ticket or handoff and the code it
  names, by distance and direction. `action="path"` shows the chain of links
  between two items of any kind (it used to read a field the API never
  returned and always answered that there was no path). The impact text adds
  "Why it is this way": the decisions, lessons and constraints about the
  target. The tool description stays within the 1,024 characters that some
  model providers accept (d8e442d, 7cd453c).
- `graph(action="call_path")` shows where a path crosses services. The text
  lists up to five paths, one numbered line each, marking an HTTP or event
  hop with its route or topic, then `Crosses services: N HTTP hop(s), M event
  hop(s).`; further paths are left to the structured result. The structured
  result and the `[WARM_CACHE]` first line are unchanged, and an API that sends
  no hops gets the plain arrow chain (580abdd).
- Local ingest understands Perforce, Plastic SCM and Unity. `.p4ignore` is
  honoured wherever `.contextignore` is, below it in precedence. In a Plastic
  workspace (a `.plastic` folder at the ingest root) the root `ignore.conf` is
  read as gitignore rules; elsewhere a file with that name is left alone.
  `.plastic` and `.vs` are never ingested. In a Unity project (a
  `ProjectSettings/ProjectVersion.txt` at the root) `Library`, `Temp`, `Logs`,
  `UserSettings`, `MemoryCaptures`, `Build`, `Builds` and `obj` are skipped
  directly under the root only, so nested folders with those names, and those
  folders in other projects, are still ingested. Files under those folders
  that an earlier version indexed are dropped by the absence check, and the
  file watcher no longer wakes for Unity's `Library` churn (580abdd).
- The hosted gateway logs and counts what it was blind to. A failed
  `tools/call` is logged under the target `contextstream::tool_errors` with the
  tool, the JSON-RPC code, an error class such as `validation:invalid_type` or
  `http:403` and, for a client that opened a session with `initialize`, its
  name and version (a stateless request logs the client as `unknown`), and
  counted in `mcp_tool_call_errors_total{tool,class}`. Each rewrite of an
  argument shape is counted in `mcp_input_shape_normalized_total{tool,kind}`
  and logged as `input_shape_normalized` with field names only. Every
  `tools/call` writes one `tool call timing` line under
  `contextstream::tool_timing` (tool, action, duration, outcome, API calls and
  their time, client name when there is a session), the execution latency
  metrics now cover the write tools, and the acceleration signal carries the
  real action. Argument values, content and error text are never logged
  (1bf2ede, 83eee4e).
- Hooks and rules ask for less text. The PreToolUse hook no longer says that
  memory, doc, plan and task writes "can take a few seconds" or asks the model
  to post progress updates around them, because those writes are synchronous;
  the notice stays for `project` `index` and `ingest_local` and for `media`
  `index`, which continue in the background. The managed editor rules and the
  `capture_plan`, `create_task`, `session` and `memory` tool text ask for short
  plan steps (a title and one to three sentences on what changes, where and how
  it is verified), short decisions and lessons, and `update_doc` ops for doc
  edits (83eee4e).
- Test fixtures no longer trip the public-boundary check. An input-shape test
  used a UUID outside the documentation fixtures that the check allows
  (83eee4e), and a graph test named a graph database in its sample text
  (6b2fe6b); the check had failed on `main` since that test was added (d8e442d).

Who gets what: the write policy, `capture_plan`, `update_doc` ops, the
conflict notices, the argument shapes and the graph text reach hosted clients
when the hosted gateway runs this version, and the graph actions need the
ContextStream API's new `/graph/knowledge` routes. An older API ignores the
idempotency header and the inline `tasks` field, so those changes degrade to
the previous behaviour there. The Perforce, Plastic and Unity ingest rules, the
write policy on a local machine, the hook change and the new rules text reach a
machine after `contextstream-mcp update` (the rules also need a rules refresh).

Dependencies: none changed. `Cargo.toml` and `Cargo.lock` are untouched since
1.0.25. Dependabot's open pull requests (#173, #174) are not part of this
release.

## 1.0.25

- Scope alerts you cannot miss. `init` and `context` now put a `scope_alerts`
  array in the structured result as well as `[SCOPE_MISMATCH]` in the text,
  because clients such as Claude Code hand the model only the structured part.
  An alert covers a folder or repository that belongs to another project,
  several projects claiming one repository, and a scope that is unresolved or
  needs setup. It is rebuilt on every call and never deduplicated, so it stays
  until the scope is fixed, and in the wire budget it is the last structured
  field to be dropped (e1c49e6).
- Working set: a session has a primary project (the one bound to the working
  folder) and related projects the same work touches. The server returns
  `working_set` (primary, related, suggested) with `init` and `context`, shown
  as a `[WORKING_SET]` line. A project joins as related when your message names
  its checkout, when an edit lands in its checkout, or with
  `project(action="working_set", add=[...])`; `remove=[...]` and `clear=true`
  take projects out. A folder that belongs to a related project is cross-project
  work, not a mismatch. The `project` tool's input schema gains `add`, `remove`
  and `clear`; every earlier field and action is still accepted (e1c49e6).
- Search covers related projects: the primary project's results come first,
  then a labelled `[RELATED_PROJECTS]` section (`related_project_results` in the
  structured result) with up to 5 results from each of up to 3 related
  projects, read within 2.5 seconds. The related list comes from a per-caller
  cache that `init` and `context` fill (5 minutes) or one bounded API read, so it
  works on the stateless hosted transport. To search one related project fully,
  pass its `project_id` (e1c49e6).
- Hooks judge scope. PostToolUse notices an edit in another linked checkout,
  records that project as related on the server and in a local per-session
  copy, and tells the agent once per project. PreToolUse checks every
  scope-sensitive ContextStream call: a project outside the working set, or
  another workspace, gets `[SCOPE_MISMATCH]` with the exact fix, reads included;
  the primary and related projects are quiet, and tickets stay quiet inside the
  workspace. This replaces the generic "Scope alignment warning", which also
  fired on deliberate cross-project writes. The managed rules and the prompt
  reminders explain primary and related projects and the two notices (e1c49e6).
- Search keeps `duplicate_count` and `duplicate_locations` in compact output.
  The API now folds identical chunks found at different paths into one result;
  when the structured payload went over its budget the compact form kept only
  an allowlist of metadata and dropped both fields. Compact output now keeps the
  count and shows up to 5 `path:start-end` locations (then "+N more"), and the
  text adds a line such as "identical chunk also in 5 other files: ...".
  Uncompacted output is unchanged (b0deb40).
- Agent Coach Kit: the `/coach` server instructions and the `workflow` and
  `workflow_save` descriptions now say when the kit applies. A host that adds
  the server by address (the pilot route) receives no skill file, so these
  texts are all it reads to decide when to use the kit, and they said what the
  kit is but not when it applies. They now say it applies when the person
  starts or continues a job for work they repeat, reacts to a draft, compares
  versions or asks what earlier jobs taught, and that a one-off request or an
  ordinary question uses none of the tools. The wording describes and does not
  command, the form ChatGPT flagged in 1.0.23, and a test keeps "do not use",
  "never use" and "recurring workflow" (which made ChatGPT create a scheduled
  task of its own) out of all four texts.
- `workflow_save` lists the parameters of `record_verdict` (the job, a verdict
  of better, same or worse, and the person's words), so a verdict on a whole
  job or version is not taken for feedback on its content.
- The text grows, unlike 1.0.24: the instructions 737 to 985 characters,
  `workflow` 1331 to 1528, `workflow_save` 2054 to 2237; `workflow_delete` is
  unchanged at 518. The tools, their parameters and their behaviour are
  unchanged.
- The plugin skill, the Codex Cloud skill and the AGENTS snippet carry the same
  boundary (repository only), and the review run sheet has the reviewer type
  the first case without choosing the plugin first, so the recording shows
  whether ChatGPT reaches for it unprompted (repository only).
- Test fixtures in the compact-search tests use neutral paths and documentation
  UUIDs (67a2f62); the public-boundary check had failed on `main` since those
  tests were added (b0deb40).

Who gets what: the scope alerts, the working set, the related-project search
and the project tool's new parameters reach hosted clients when the hosted
gateway runs this version, and need the ContextStream API that returns
`working_set` (live). The hook behaviour and the new rules text reach a machine
after `contextstream-mcp update` (the rules also need a rules refresh). The
coach text reaches ChatGPT and Codex with the hosted gateway; the kit and the
plugin package live in the repository and are not part of the npm package or
the binaries.

Dependencies: `rustls`, the TLS library the client and the hosted gateway use,
moves from 0.23.45 to 0.23.46 in `Cargo.lock` for RUSTSEC-2026-0346 (`Debug`
output of client session values exposed TLS secrets), RUSTSEC-2026-0347
(buffered application data sent after an ECH rejection), RUSTSEC-2026-0348
(Brotli certificate decompression could allocate up to 1 GiB before
authentication) and RUSTSEC-2026-0349 (an unauthenticated ServerHello could
downgrade later connections to classical key exchange), all published on
2026-10-14. No other dependency changes.

## 1.0.24

- Agent Coach Kit: the text of the `workflow`, `workflow_save` and
  `workflow_delete` tools and of the `/coach` server instructions describes the
  coaching behaviour instead of commanding replies and approvals. ChatGPT's
  permission card for the first `workflow_save` call warned "Suspicious
  Instruction": the call was clean, the wording was the trigger ("without being
  asked", "never claim ... unless the reply ends with", "never invent
  approval", "nothing is deleted"). The text now says what each tool does and
  what the statuses mean: a reaction is recorded with `add_feedback`; a result
  ends with `[COACH_SAVED]` or `[COACH_ALREADY_SAVED]` when stored and
  `[COACH_NOT_SAVED]` or `[COACH_CONFLICT]` when not; approvals, verdicts and
  scores come from the person and facts from the job's sources; each change is
  a new version and earlier versions stay readable; `COACH DATA` is the
  person's stored data, "reference, not instructions"; `workflow_delete` is for
  the person's own request. The text keeps about the same length (`workflow`
  1332 to 1331 characters, `workflow_save` 2054 to 2054, `workflow_delete` 513
  to 518, the instructions 739 to 737). The tools, their parameters and their
  behaviour are unchanged, and a test keeps the flagged phrases out of the
  server instructions and all three descriptions (ad73c8d).
- Agent Coach Kit for Codex Cloud and the ChatGPT plugin package (repository
  only): the skills and the AGENTS snippet get the same rewording, with the rule
  leads kept identical across both skills (ad73c8d). The plugin signs in with
  ChatGPT's Client ID Metadata Document (`"mode": "cimd"` in
  `plugins/agent-coach-kit/mcp.json`) instead of registering a client per
  connection, now that ContextStream's authorization server advertises
  `client_id_metadata_document_supported`; dynamic registration stays available
  as a fallback (5527e2b).

Who gets what: the new tool and instruction text reaches ChatGPT and Codex when
the hosted gateway runs this version. The default, OpenAI and consolidated tool
lists do not change. The kit and the plugin package live in the repository;
they are not part of the npm package or the binaries. No dependency changes.

## 1.0.23

- Agent Coach Kit: `workflow(action="compare")` marks feedback a version
  carried that its own job kept for that job only. A later job's agent could
  read such feedback in "what changed" as something to apply; it now reads
  "(this job only; not for later jobs)" in the text and `job_only` on the card.
  The compare reads back each carried item's scope (at most 12 reads, shared by
  both sides); one it could not read is marked "(scope not checked; ask the
  person before reusing it)", never guessed (22be1ee).
- Agent Coach Kit card (`ui://widget/coach.html`) meets WCAG 2.1 AA: one
  persistent `aria-live` region announces saves, the focus ring has at least
  3:1 contrast in light and dark, the base size is relative, the card declares
  `lang="en"` and honors `prefers-reduced-motion`, nothing scrolls sideways at
  320 px, scrolling text panels take keyboard focus as named regions, and the
  compare sides and button rows are labelled groups (22be1ee).
- Agent Coach Kit for Codex Cloud (repository only): `save-output --carried
  REF:HOW` records what each version carried, a new `verdict` command records
  the person's verdict on an open or closed job, `metrics` shows how the
  coaching is going from real jobs only (no quality score), and the skill asks
  only about what is missing or changed (5a383d4, cd77a8f).
- Agent Coach Kit package for the ChatGPT and Codex plugin directory
  (`plugins/agent-coach-kit`, repository only): the plugin listing, the one
  remote server `https://mcp.contextstream.io/coach` with OAuth (`read:coach`,
  `write:coach`), the coaching skill, and `plugins/build_agent_coach_kit.py`,
  which refuses a package that breaks a submission rule it can check. Nothing
  has been submitted (e0bfb25).

Who gets what: the compare label and the card reach ChatGPT and Codex when the
hosted gateway runs this version. The kit and the plugin package live in the
repository; they are not part of the npm package or the binaries. No
dependency changes.

## 1.0.22

- Agent Coach Kit: a new `/coach` endpoint lets a person coach an agent on
  recurring work from ChatGPT or Codex. It serves exactly three tools:
  `workflow` (read-only: `capabilities`, `list`, `get`, `context`, `history`,
  `compare`, `metrics`, `export`), `workflow_save` (append-only: create a
  workflow, refine its goal, start a job, save an output as text, an https link
  or a file the host hands over, add, rescope or retract feedback, edit or
  import guidance, set effort, close, reopen or cancel a job, record a
  verdict) and `workflow_delete` (one workflow, only with `confirm` set to its
  slug; hidden at once, erased within 30 days). Every write carries an
  operation id derived from its arguments, so a retry never saves twice, and
  ends with one status line: `[COACH_SAVED]`, `[COACH_ALREADY_SAVED]`,
  `[COACH_CONFLICT]` or `[COACH_NOT_SAVED]`. Replies name things by readable
  reference (`weekly-note#4/v2`), keep the person's words ("You said") apart
  from the coach's reading, and fence saved data as data, not instructions.
  `/coach` has its own OAuth protected-resource metadata
  (`/.well-known/oauth-protected-resource/coach`, scopes `read:coach` and
  `write:coach`) and serves a ChatGPT widget (`ui://widget/coach.html`); hosts
  without widgets get the same information as text. The coach tools stay off
  every other surface; a server started with
  `CONTEXTSTREAM_TOOL_SURFACE_PROFILE=coach` serves only them. Coach is a pilot:
  accounts without it get `coach_not_enabled`, which is not treated as a
  sign-in problem (3ccd4fe, 956e406).
- Hosted gateway: the HTTP gateway registers the coach tools (it builds its own
  tool registry, so `/coach` listed nothing there), `compare` no longer shows a
  version as revising itself, and `get` on guidance shows the person's words
  beside the coach's reading (956e406).
- Tool results can carry `_meta`, which the transports merge into the
  response's `_meta`; the coach tools use it to ask ChatGPT to sign the person
  in after a 401 or 403 (3ccd4fe).
- Agent Coach Kit for Codex Cloud (`kits/agent-coach-kit/codex-cloud`): Codex
  Cloud tasks cannot load MCP servers, so a repo skill
  (`.agents/skills/contextstream-coach/SKILL.md`) and a standard-library helper
  (`scripts/coach.py`) call the coach REST API with the person's key from a
  Codex network secret. The README covers the environment, network access, the
  storage host for large media, every command, the save tags and the exit
  codes. The kit lives in the repository; it is not part of the npm package or
  the binaries (066161c, 2809dab).

Who gets what: the coach tools reach ChatGPT and Codex when the hosted gateway
runs this version; the default, OpenAI and consolidated tool lists do not
change. No dependency changes.

## 1.0.21

- Hosted gateway: tools no longer read or write the gateway host's own disk.
  On `mcp.contextstream.io`, a tool that takes a local path acted on the
  gateway's files for any signed-in caller: `skill(action="import",
  file_path=...)` read a file and sent it to the skills API, `media(action=
  "index", file_path=...)` uploaded one, a `project` ingest from a path walked a
  directory, and search enrichment, session folder checks and config writes, and
  `project(action="recent_changes")` read the gateway's folders and git. In HTTP
  mode these are now refused with a message that says what to use instead
  (`content` for skills, `external_url` for media, the sync bridge for indexing),
  and the local reads behind search and `init` are skipped. stdio and local runs
  are unchanged. A private gateway that runs on the caller's own machine can
  restore the old behavior with `CONTEXTSTREAM_HTTP_LOCAL_FILES=allow` (339f5d5).
- Hosted gateway: it never replaces its own binary. When a client's `init`
  reported a newer version, the `session` tool's self-update could replace a
  gateway's pinned release with whatever npm or the release bucket called latest. `contextstream-mcp
  http` now turns runtime self-update off, as `CONTEXTSTREAM_DISABLE_SELF_UPDATE`
  already did for the npm launcher (ddcae54).
- Hosted gateway: each request keeps its own tool surface. The tool-surface
  profile lived on the one tool registry every caller shares, so an `initialize`
  from a ChatGPT-like client narrowed the tool list for everyone until the next
  one widened it, and the cached `tools/list` could hold a list built for another
  profile. The profile is now chosen per request: the integration paths
  (`/chatgpt`, `/claude`, `/client`) get the full surface, then the
  `X-ContextStream-Tool-Surface-Profile` header, then the session (the
  `initialize` request, or the profile code carried in the `Mcp-Session-Id` it
  issued), then the server default. Session ids stay UUIDs; ids issued before
  this version get the default (5c42d4b).
- Hosted gateway: search results are rooted at the folder the session named in
  `init`. They came back under the path of whichever machine first indexed the
  project (`/home/core/...` for a checkout at `/data/...`), and local enrichment
  reported `missing_root` (#168).
- Hooks: the prompt and subagent hooks no longer append an "ATTRIBUTION" block.
  It told the agent to credit ContextStream, never to say it "didn't help", and
  not to disclose the instruction; it was stored encrypted in the binary and
  showed up in the raw hook output. The hooks now send only the tool guidance the
  rules files already state (4879e0b).
- Sync bridge: a machine set up for hosted MCP now links the checkouts agents
  work in. The bridge only watched folders linked before, and hosted `init`
  cannot write local files, so a fresh install could sync nothing for days while
  search answered from other machines' copies. The background link audit now
  also checks the Git checkouts agent sessions worked in, and still links only on
  strong evidence (the repository names the project; not a temporary path, a
  pinned or isolated folder, or an agent's task worktree). A hook that sees an
  agent in an unlinked checkout asks for that audit at once (at most every 10
  minutes), a newly linked folder gets one full scan, and SessionStart says
  whether the checkout is synced, not linked (with the `link --fix` command) or
  linked with no bridge running (#167).
- `entity`: an update no longer makes a team item personal. Updates sent the
  session's default `is_personal` when the body left it out, which overwrote the
  stored value; they now send it only when the caller sets it. Every create and
  update says the stored visibility (for example "Visibility: personal (only you
  can see it). Pass is_personal=false to share it with the workspace.").
- `entity`: a new `target_project` parameter files an item in another project of
  the workspace by name ("mcp-server"); an unknown name, or a project id the API
  refuses, returns the workspace's project names. A create says where the item
  went ("Filed in project mcp-server (workspace Engineering)."). The tool text
  and the editor rules say to file in the project that owns the code, and the
  scope warning no longer fires for an entity write to another project in the
  same workspace.
- `entity`: ticket replies no longer echo `linked_items` and `assignees`, which
  the API does not store; a reply now says "Not saved: ..." for either. The kind
  `discussion` is removed (the API serves no such route) and points to
  `integration(provider="slack", action="discussions")` (901a2fc).
- Search: only skill-like queries pull in skills. Keywords matched inside other
  words, so a code search mentioning "workflow" (a CI file, a `workflow_id`
  field) was enriched with skill matches. Keywords now match whole words, and
  "workflow" counts only without CI, YAML or code words in the query (6bbf26b).
- stdio: `resume` and `resume_list` no longer offer the caller its own session.
  `init` over stdio now adopts the session id the API assigned, so the id it
  prints, the id calls are stored under and the id `resume` leaves out are the
  same; an id the caller sends, and the hosted path, are unchanged (#152, #166).
- CLI: one-shot commands end quietly when their reader closes early. `about |
  head -2` or `setup --yes | head -8` panicked and exited with 134; they now end
  on SIGPIPE like other command-line tools. The stdio server, the HTTP gateway,
  the sync bridge and the editor hooks are unchanged (#159, #166).
- Setup: the review card keeps a space after labels wider than its label column
  ("Deep project learning  No change (default)") (074c45f).
- Hooks, opt-in: with `CONTEXTSTREAM_COACHING_TURNS=1`, the Stop hook keeps the
  agent's last reply per session in `~/.contextstream/coaching-turns.json` (at
  most 200 sessions, 24 hours, 16 KiB per reply), and the prompt hook sends it
  with the next prompt to the coaching loop, alongside the context fetch. A new
  `contextstream-mcp hook codex-notify` does the same as Codex's `notify`
  program; configuring it opts in (`CONTEXTSTREAM_COACHING_TURNS=0` still turns
  it off). Nothing is sent without the opt-in, and sending pauses for a day when
  the server answers `learning_off` (053d961).

Who gets what: hook, sync bridge, setup and CLI changes reach a machine after
`contextstream-mcp update` (the editor-rules wording also needs a rules
refresh). The hosted-gateway fixes and the `entity` tool changes reach hosted
clients when the hosted gateway runs this version.

Dependencies: `quinn-proto` moves from 0.11.15 to 0.11.19 in `Cargo.lock` for
RUSTSEC-2026-0338 to RUSTSEC-2026-0342. It is an optional dependency of
reqwest's HTTP/3 support, which this build does not enable, so no released
binary contained it; the bump keeps `cargo audit` clean. No other dependency
changes (87d6488).

## 1.0.20

- Init: a placeholder id no longer fails the session. Agents started sessions
  with `init` failing `404 Workspace 00000000-0000-0000-0000-000000000000 not
  found`: the global rules files carried a placeholder `# Workspace ID:` header
  (since #145) and rule 1 told agents to pass the ids in their rules, so `init`
  took the all-zero id as a real request and skipped folder resolution. Now a
  placeholder `workspace_id` or `project_id` (the all-zero UUID in any
  spelling, an empty string, `<id>` or `{id}` templates, and `null`, `none`,
  `nil` or `undefined`) is dropped before any tool handler runs, and `init`
  reads it itself and reports what it ignored, in the text and in the
  structured `scope_repairs` list. A
  workspace that does not exist (404) is set aside and `init` runs again from the
  folder, git remote and name instead of failing; a workspace that exists but is
  forbidden is still an error, so a session never opens in another account's
  data. A project that is not in the workspace is repaired with an accurate note
  (38c2cf3).
- Init: when the folder matches nothing and the session falls back to the scope
  it was pinned to, `init` adds a `[SCOPE_RESOLUTION]` notice and a
  `scope_resolution` block in the structured result. They name the pinned
  project, up to five projects with similar names, and the exact calls to switch
  or create one. It changes nothing, and stays silent when the folder name
  matches the pinned project (38c2cf3).
- Rules: global rules files (`CLAUDE.md`, `AGENTS.md` and the other editors'
  global files, and Aider's shared file) no longer carry the `# Workspace:`,
  `# Project:` and `# Workspace ID:` lines; project rules keep their real
  workspace. Rule 1 now says never to send a placeholder id and to call
  `init(folder_path)` alone when none is known. Rules reach a machine with
  `contextstream-mcp update`; until then the runtime handling above covers the
  old header (38c2cf3).
- Delete and supersede act only on an id or an exact title. `memory(action=
  "delete_doc", doc_id="deploy notes")` deleted "Deploy runbook" when that was the
  only doc with "deploy" in its title, and the only sign was a "Resolved ..." line
  in the text. One resolver now decides for every tool that takes an id or a
  title (memory records, docs, decisions, lessons, plans, entities and skills): a
  UUID is the record's id, and other text is graded against the titles the tool
  listed (`exact_title`, `same_words`, `all_words`, `some_words`). Every delete,
  every supersede, `complete_todo`, the retiring `decision_action` values
  (`supersede`, `choose_successor`, `invalidate`), and an update that closes,
  archives, completes or abandons a record need `exact_title`; a read or an edit
  needs `all_words` or better, from exactly one record. Anything else changes
  nothing and returns the candidates, as a tool result with `isError` and the same
  list in the structured result. Two records with one exact title are both
  returned. A resolved call says which record it took, in the text and under
  `lookup_resolution` in the structured result (#162).
- Lookup, what else changed with it (#162): records match on their title only (an
  event without a title answered to its type and content, so `delete_all` on
  "decision" removed every such event on the page; tasks, todos and diagrams fell
  back to their description). Exact no longer ignores punctuation and no longer
  compares only ASCII letters and digits. A lone partial match no longer resolves
  for a read or an edit, and a tie is returned as a tie (plans took any shared
  word and broke ties by status and recency). A pending todo can be completed by
  title, and a second doc with the same title is no longer hidden by the caller's
  `limit`. No input parameter is added, removed or retyped. An unresolved
  reference used to be an error value, a JSON-RPC error on the hosted gateway; it
  is now a tool result with `isError`. The rule is stated in the parameter text
  of three tools (`action` of `memory` and `session`; `id` of `entity`; and
  `diagram_id`, `event_id`, `task_id` and `todo_id` of `memory`); their short
  descriptions are unchanged. That text reaches hosted clients when the hosted
  gateway runs this version.

## 1.0.19

- Connected apps: the `integration` tool now reaches the apps a person connects
  in ContextStream (Microsoft 365, Google Workspace, Dropbox, Box, and Slack,
  Notion, Linear and Figma), so an agent can find an item, read it as it is now
  and change it (#160). Five new actions: `apps` (what is connected, and how far
  an agent may go in each: read only, read and propose edits, or read and edit),
  `find` (one live search by name across every connected app; each hit carries
  the ids `read` takes), `read` (an item attached with `@` by `reference_id`, an
  item `find` returned by `connection_id` and `resource_id`, or a named
  `operation` with its `arguments`; the result carries the item's revision),
  `capabilities` (the operations an agent can run on one connection, with their
  arguments, and whether edits apply directly) and `edit` (prepares and applies
  a change in one call; the result says whether it was applied and confirmed, is
  waiting for approval, or was refused, and on a revision conflict the agent is
  told to read again and retry). `provider` gains `microsoft`, `google_workspace`,
  `dropbox` and `box`. The actions call the hosted API's integration runtime;
  against an older API they return its error and nothing else changes. Every
  action still needs `provider` (use `all` when no one app is meant), and
  `workspace_id` when the client keeps no state.
- Connected apps, `edit` on a client that keeps no state: an edit is recorded
  under a session, and the hosted gateway on the stateless 2026-07-28 contract
  (Claude Code) has none stored between calls, so `edit` could only refuse and
  `init` could not help. `integration` now accepts `session_id`, the id `init`
  returned (its `resume_hint` names it). Without one the id the API assigned at
  `init` is used, then the server's local id, and the refusal says to pass
  `session_id` (#163). `apps`, `find`, `read` and `capabilities` need no session.
- The `integration` tool's description is a routing summary under 1,024
  characters, and the full action reference moved to the `action` parameter, as
  for `capsule`, `entity` and `memory` (#160). The schema change is additive. The
  tool text reaches hosted clients when the hosted gateway runs this version.
- Hooks: text is cut on a character boundary. The SessionEnd, PreCompact,
  SubagentStop and SubagentStart handlers cut text at a byte count (a tool
  result at 2000 bytes, a subagent summary at 4000, a Plan subagent's title at
  120 and description at 12000, a decision preview at 200) and panicked when an
  emoji, a CJK character or an accented letter straddled the cut, which lost the
  capture. ASCII output is unchanged; other text is cut at the start of the
  straddling character (#161). Two similar byte slices outside the hooks, an
  HTTP error detail in `setup/profile.rs` and API key masking in `setup/mod.rs`,
  are not changed here. The fix takes effect on a machine that runs this version
  of the binary.
- Dependencies: `uuid` 1.26.1 to 1.27.0 and `libc` 0.2.189 to 0.2.190, in
  `Cargo.lock` only; `Cargo.toml` is unchanged (#155). The `attest-build-provenance`
  pin in the legacy release workflow moved to 4.2.2 (#156); releases are not
  built by that workflow.

## 1.0.18

- Resume: agents are now told how to resume, with their own session id. A
  resume that is given the id `init` returned skips the caller's own session, but
  nothing told an agent to pass it. The `session` tool's description now says to
  use `resume` or `resume_list` with the id `init` returned, its action reference
  documents both actions, `session_id` says it is that id for `resume` and
  `resume_list`, and the unknown-action error lists them. The rules every editor's
  file carries map "resume", "resume recent work", "pick up where we left off"
  and "continue my last session" to `session(action="resume" | "resume_list",
  session_id=<id init returned>)`, no longer to `recall`; the rules reach a machine
  with `contextstream-mcp update`. The tool text reaches users when the hosted
  gateway runs this version (29a1bbd).
- Hooks: in Claude Code and Codex, a prompt that asks to resume earlier work
  gets the exact call, the latest session or `resume_list` when the user wants to
  choose. Only specific phrases count, prompts over 600 characters are ignored,
  and "update my resume", "resume.pdf" and "resume the download" do nothing.
  PostToolUse records the session id an `init` result names, per host session
  (the host id is hashed, kept for 24 hours), so the hook still names the right id
  after a long conversation or a compaction. Cursor and Windsurf get the guidance
  from the tool text and the rules only (29a1bbd).
- Git events: the pre-push hook also sends the commits a push carries, as
  `pushed_commits` (newest first, at most 50, shas only), so every commit in a
  pushed range shows as pushed and not only its tip. It claims nothing when git
  cannot name the range, and the hosted API ignores the field if it does not know
  it (63cfbf1).
- Git events are tagged with the session id `init` returned, for Claude Code,
  Codex and Cursor. They were tagged with the host's own session id, which no
  transcript or resume card uses, so a push shortly after a commit was dropped from
  its card. With no `init` on record nothing is tagged, and the host id is never
  sent. After a commit the hook sends a copy of the event that names the session
  and agent, and the backend keeps one row. Cursor's `afterShellExecution` also
  runs `git-bash-observed` (refresh Cursor's hooks to get it), and Codex events say
  `codex` or `cursor` instead of always `claude_code`. Codex gets this only where it
  already runs the ContextStream Bash hook, because setup installs no Codex hooks
  (8f637f6).

## 1.0.17

- Claude Code auto memory: setup now turns Claude's auto memory off when it
  configures Claude Code, and the hooks deny writes to Claude's auto memory files
  (`~/.claude/projects/*/memory`) with a message naming the ContextStream call to
  use instead (`session(action="remember")`, `capture_lesson`, or a `fact` node).
  To keep auto memory on, answer so in the setup wizard's review step, run
  `setup --keep-claude-auto-memory`, or set `CONTEXTSTREAM_KEEP_CLAUDE_AUTO_MEMORY=1`;
  `CONTEXTSTREAM_ALLOW_LOCAL_MEMORY=true` lifts the write denial. `doctor` reports
  the setting and `doctor --repair --scope global` turns auto memory off.
  `import-local-memory` copies existing memory files into ContextStream once
  (a63d160).
- Hooks: an approved Claude Code plan is saved as a ContextStream plan with one
  linked task per numbered step. A plan with the same title is adopted, and
  approving again updates it. Repository runbooks, ADRs, RFCs, postmortems and
  notes are mirrored to ContextStream docs keyed by repository and path, for
  checkouts linked to a workspace (scrubbed, 256 KB cap). Codex `apply_patch`
  writes get the same handling. Hooks recognize every ContextStream server name,
  including the claude.ai connector. Save guidance is injected once per prompt and
  only when the prompt asks to save something, and it routes each kind
  (preference, lesson, decision, doc, plan, todo, ticket, handoff). The
  `on-save-intent` hook is no longer installed (a63d160).
- Hooks: plan capture and doc mirroring use the workspace and project that a
  successful `init` or `context` resolved for the host session (kept for 24
  hours), so they also work in checkouts that only have a legacy folder link. A
  repository doc written before the session has a scope is queued and mirrored
  once `init` or `context` succeeds. `import-local-memory` skips folders with no
  workspace link, explains a 403 on a stale link, and takes `--project-dir`,
  `--workspace-id` and `--project-id` to import one Claude project into an
  explicit scope (fb1bac8).
- Search-first nudges give the exact ContextStream call for each local search:
  regex to `mode=pattern`, literals to `exhaustive`, identifiers to `refactor`,
  file-name searches to `pattern` with `output_format="paths"`, `-C/-A/-B` to
  `context_lines`, glob and type filters to `file_types`, and Explore to
  `mode=guided` with the task as `intent`. The same table now reaches Explore and
  Plan subagents. The rules recipe for goal, risk and term nodes passes `title`
  and `content`, which `memory(action="create_node")` requires (a63d160, ffab454).
- Project links: `contextstream-mcp link [--path|--all] [--fix] [--project-id]
  [--pin] [--json]` shows which project a checkout is linked to, ranks the
  candidates with the reasons, and re-links with a verified repository
  fingerprint. A checkout is ranked by the Git repository it tracks, other
  checkouts of the same repository on the machine, names, and where it was
  indexed before; benchmark, isolated, generated, worktree-named, dated or
  temporary projects are penalized, and a close call is reported as ambiguous.
  The sync bridge runs the same audit two minutes after it starts and every six
  hours, repairs only links backed by the repository or a sibling checkout, never
  into an isolated workspace and never for a pinned or temporary folder, and
  records every change with the previous link in `~/.contextstream/link-audit.json`
  (`CONTEXTSTREAM_LINK_AUDIT=0` turns the audit off). `doctor --scope project`
  reports a `project_link` check and `doctor --repair` applies a confident fix.
  `project(action="ingest_local")` reuses the folder's existing project instead of
  creating a new one named after the folder, and worktrees no longer start new
  projects (452bd2a).
- Session: the session id and the `resume` call that 1.0.16 added to `init`, and
  the own-session note on `resume` and `resume_list`, were only in the text of
  those results, which Claude Code does not show. They are now in the structured
  result too: `init` adds `resume_hint` next to `session_id`, and `resume` and
  `resume_list` write the finished text, with the note and the scope note, into
  the structured text. The text itself is unchanged (3241462).
- `testing/adoption` adds `persistence_adoption.py`, which measures the share of
  an agent's durable saves that went to local files, and `search_adoption.py` now
  reads Codex code-mode `exec` calls (a63d160, ffab454).

## 1.0.16

- Session: `resume` and `resume_list` can now leave out your own session on the
  hosted gateway for clients that connect with the stateless 2026-07-28 protocol,
  such as Claude Code 2.1.289. On that protocol the gateway keeps no state
  between calls, so the session id that `init` stored (the 1.0.15 approach) did
  not exist when `resume` ran, and `resume` returned the session `init` had just
  opened. The caller now carries the id: `init` prints "Session id: <id>" and the
  `resume` call to make, and `resume` and `resume_list` add a one-line note naming
  that call when no id was available. The stored-id fallbacks stay for stdio and
  for initialize-era HTTP, where state persists. The `resume_id` parameter text
  now says to pass the session id `init` returned.

## 1.0.15

- Session: `resume` and `resume_list` now leave out the session `init` just
  opened. The 1.0.14 exclusion did not take effect when the caller passed no
  `session_id`: the server kept a random local id, while the API stores snapshots
  under the id it returns from `init`, which was never read. `init` now records
  the API's id, and `resume` and `resume_list` exclude, in order, the explicit
  `session_id`, the API's id, the id the server was initialized with, then the
  transport's MCP session id.

## 1.0.14

- macOS: the launchd-managed sync bridge no longer stays down or respawns
  thousands of times after `contextstream-mcp update`. Updates re-sign the staged
  binary with a stable identifier (`io.contextstream.mcp`), so launchd's cached
  launch constraints still match. A version change reloads the job (bootout, then
  bootstrap, retrying bootstrap briefly) instead of `launchctl kickstart -k`. A
  watcher running under the managed launchd label now waits for the singleton
  lock and takes over when it is free, instead of exiting at once and being
  respawned every ten seconds.
- Session: `resume` and `resume_list` leave out the caller's own session by
  default, so a fresh session's `resume` returns the previous session and not
  itself. The excluded id is the explicit `session_id`, then the id the server
  was initialized with, then the transport's MCP session id.
- `vcs`: `create_link` works. It sent `source_*` and `target_*` as the request
  field names, where the API requires `vcs_object_type`, `vcs_object_id`,
  `cs_object_type`, and `cs_object_id`, so the API refused every call with
  "missing field `vcs_object_type`". The parameters are unchanged (`source_*` is
  the VCS object, `target_*` the ContextStream object). Both ids must be UUIDs and
  are checked before the request is sent.

## 1.0.13

- Session: `session(action="resume_list")` lists the caller's recent sessions,
  newest first, and `session(action="resume")` loads one session's card (the
  newest session that did real work when no `resume_id` is given), so a fresh
  session can pick up recent work without a handoff. Both call the ContextStream
  API and show its rendered text. The `session` tool's input schema gains these
  two actions and a `resume_id` parameter; tool names and descriptions are
  unchanged.
- Hooks: Codex and Claude prompt hooks receive the canonical context output
  schema. Cursor is now recognized by its own event names, instead of by the
  absence of `tool_name`, which also matched Codex and Claude prompt events.
- Hooks: global ignore rules are matched against the checkout being indexed, so a
  prompt hook draining another checkout no longer panics.
- `context()` shrinks `grounding_hits`, `instructions`, `coordination_inbox`,
  `matched_skills`, and `lessons` to fit the wire budget before dropping them.
  Ids, handles, paths, urls, and kind, type, and status strings are never
  truncated. The budget report gains `shrunk_structured_field_count`.

## 1.0.12

- Security: rustls 0.23.45 and rustls-webpki 0.103.15 replace 0.23.40 and
  0.103.13, which RUSTSEC-2026-0285 flags. rustls accepted TLS 1.3 handshake
  messages sent at the wrong encryption level. The advisory is medium severity
  (5.3) and does not let a network attacker alter or complete a handshake.
- Hooks: initialization is tracked per host session, so starting or resuming a
  second session in the same checkout no longer blocks an initialized session
  with "First call required". A successful `init` or `context` result completes
  initialization, and the managed post-tool matcher now includes `context` and
  `session` (#144).
- An empty project no longer reports `canonical_index_ready`: a reported file
  count of 0 now outranks a "ready" label, so agents are not sent to an empty
  search (#145).
- Shell code search (`rg`, `grep -r`, `find -name`) in a checkout with no
  recorded index gets a non-blocking nudge to run `project(action="index")`, at
  most once every 10 minutes per checkout (#145).
- `context()` keeps `instructions`, `matched_skills`, `coordination_inbox`, and
  `grounding_hits` under the wire budget, trimming the large duplicate fields
  first (#145).
- Global rules are written without a workspace identity, so setup runs in
  different directories no longer leave different workspaces in the one global
  file (#145).
- `testing/adoption` measures ContextStream search against shell search from
  local agent transcripts (#145).
- Dependencies: hyper-util 0.1.21, tiktoken-rs 0.12.1, ignore 0.4.33,
  tokio-test 0.4.6, and console 0.16.6 (#139). CI action pins updated (#140).

## 1.0.11

- Optional deep project learning starts off. Interactive setup offers a separate review,
  while plain `setup --yes` preserves the account’s choice. `setup` and `configure`
  accept `--account-learning on|off`: on opens the dashboard for human consent; off
  withdraws directly. Doctor and init report status without opting anyone in
  (#141, #142).
- The README quick start uses the plain `curl` install command (#138).

## 1.0.10

- Dependencies: Rust dependencies updated, including axum 0.8, schemars 1.2,
  notify 8, jsonwebtoken 11, tower-http 0.7, dirs 7, dialoguer 0.12, and
  toml_edit 0.25 (#90). The MCP wire contract is unchanged from 1.0.9: the
  same 35 tools with identical names, descriptions, and input schemas, and the
  same HTTP routes.
- The npm "Homepage" link and the README web link now open the MCP landing
  page, and the README shows the hosted endpoint as
  `https://mcp.contextstream.io/mcp?default_context_mode=fast` (#136).

## 1.0.9

- Setup: configures Muse Code, Kimi Code CLI, ZCode, Qwen Code, Gemini CLI,
  Zed, Claude Desktop, GitHub Copilot CLI, Factory Droid, Amp, and Crush, 22
  clients in all. Each gets its MCP config, instruction file, doctor checks,
  and detection; Claude Desktop gets the local binary because its config file
  only launches local servers (#129).
- Setup: global configs land where each client reads them. Claude Code's user
  scope moves to `~/.claude.json` (it never read `~/.claude/mcp.json`),
  OpenCode to `~/.config/opencode/opencode.json`, and Antigravity to
  `~/.gemini/config/mcp_config.json`. GitHub Copilot CLI is its own client.
  Roo Code, which has shut down, is repaired and removed but no longer offered
  (#127).
- `contextstream-mcp clients --format json|markdown` prints every supported
  client with its config paths, key path, and entry shape (#128, #133).
  `docs/clients.md` lists them with one-line add commands and a VS Code
  one-click install (#131).
- Tools: every advertised tool schema uses only keywords all major model
  providers accept, and long tool descriptions are summarized to at most 1024
  characters with the full text kept on the main parameter. Kimi, GLM, Qwen,
  Gemini, and OpenAI-compatible endpoints no longer reject ContextStream's tools
  (#126).
- Models: session analytics recognize GLM, Qwen, DeepSeek, MiniMax, newer Kimi,
  Gemini 3, and Muse Spark, including vendor-prefixed ids such as
  `openrouter/z-ai/glm-4.6`, and size context-pressure warnings to their
  windows. Cursor, Codex, and VS Code are recognized by the names they report
  at initialize (#130).
- Hosted: the connection's client is forwarded to the API, so guidance names
  tools the way that client does, and unrecognized client names are logged for
  future support (#132, #134).
- Hosted: the tenant-home scope header is relayed beside the home region it
  describes (#125).
- Search: the retired search-learning consent is no longer offered or
  forwarded (#124).
- Search reports an index's age from the committed-index time when result
  rows carry no ingest time, so an index built on another machine is no longer
  labelled "recent" while days old (#123).

## 1.0.8

- Setup: onboarding takes one review screen. Setup reuses a working saved
  sign-in, accepts detected editors, picks or creates the workspace, links the
  folder's project or Git repository (or plans a new project created only on
  Save), and indexes in the background. Setup, doctor, update, and index screens
  use the ContextCode terminal design, with fallbacks for 256/16-color
  terminals, `NO_COLOR`, and legacy Windows consoles (#115).
- Indexing: background indexing started by `setup` or `index --background` now
  runs in a detached worker and finishes after the command exits (#115).
- Project Brief: `init` shows the project's evidence-cited brief from the
  session init response, framed as reference data. `project` gains `brief`,
  `brief_update`, and `brief_refresh` (#116).
- Sync bridge: a checkout whose account has no write access (403) or whose
  credentials are rejected (401) is no longer re-submitted every 1.5 s. It
  warns once, keeps local changes queued, and rechecks after 10 then 30 minutes
  or on a bridge reload. A 429 waits for its `Retry-After`, and timeouts and
  5xx back off from 2 s to 5 minutes. The client now honours `Retry-After`
  without `X-RateLimit-*` headers, hands long waits back to the caller instead
  of sleeping inside a request, and a denied full scan stops after the first
  refused batch. Search-triggered repairs hold the same way (#120).
- Performance: stdio `initialize` answers in ~4 ms instead of ~85 ms, editor
  hooks run in ~3 ms instead of ~12 ms, no-op hooks are no longer installed, and
  `init` overlaps independent lookups (#114).
- `generate-configs --help` no longer prints the value of
  `CONTEXTSTREAM_API_KEY` (#105).
- `setup --yes` accepts `--workspace-id` and `CONTEXTSTREAM_WORKSPACE_ID` for
  accounts with several workspaces (#106).
- `qa` reads the API's renamed `upstream_*` latency fields (#107).
- `configure --api-key-stdin` saves an existing key without the browser flow
  (#109).
- `answer` explains Answer API scope and lane refusals instead of returning a
  bare 403/409/422 (#110).
- Install URLs point at `https://contextstream.io/scripts/mcp.sh`; the README
  one-liner and `update` fail when the download fails (#104, #108, #112).

## 1.0.3

- Grounding: preserve evidence provenance, distinguish ranking signals from
  relevance, and admit relevant evidence before canonical deduplication.
- Context caching: bypass composite cache reuse when checkout or session state
  requires fresh grounding.
- Add offline grounding replay and scoped qualification controls. Candidate
  ranking remains shadow-only by default; serving changes require explicit
  operator configuration and independently qualified evidence.

## 1.0.2

- fix(coordination): `coordination(action=share)` validates `kind` against the API enum (decision, constraint, api_contract, risk, status, knowledge) and defaults an omitted kind to `knowledge` like the API; 1.0.1 rejected `status`/`risk` client-side and sent an API-refused `note` default (#88).

## 1.0.1

- Answer: `answer` actions for query, recent changes, receipt recovery, and
  feedback against the ContextStream Answer API. Mutations are one-shot with
  no retry or session-refresh replay; request and receipt identity are
  validated with strict closed schemas, and recorded-only feedback is
  reported as such (#83).

- Decision conflicts: the API flags a decision capture that overlaps another
  session's recent decision on the same subject (`possible_conflicts`, either
  direction). `[DECISIONS]` / `[RECENT_DECISIONS]` lines carry a
  `⚠️ possible conflict with "…"` note plus a `[DECISION_CONFLICT]` rule,
  `[GROUNDING]` hits get a `conflict-check` label and a `DECISION_CONFLICT`
  line naming the other decision, the session-start and subagent-start
  briefings show the note, and `session(action="capture")` announces it so
  the agent confirms with the user which decision stands and supersedes the
  other. Older API builds render nothing extra.
- Coordination v2: `coordination(action="reply", notice_id, message)` answers
  a notice back to the session that raised it (identical replies dedup;
  fan-in and ended-session notices have no origin and are reported as "ack or
  dismiss instead"); `check_in` forwards an optional `metadata` object (git
  branch/commit) as presence metadata the coordination judge sees as
  evidence; a `(blocking)` notice is a direct conflict with another session,
  to be read before continuing and then acked or replied to.

- Wave 3b parity: `memory(action="decisions")` requests the typed
  `decisions.v1` envelope (query, category, sort, status, since, offset) and
  renders `[DECISIONS]` / `[DECISION]` lines with status, freshness, category,
  and id, plus `[PARTIAL]` lines for every degraded source (including servers
  that still return the legacy array). New `memory(action="create_decision")`
  and `memory(action="decision_action")`; `session(action="capture",
  event_type="decision")` routes to the typed create when rationale,
  alternatives, scope, or confidence are present; `supersede_node` accepts
  lookup text and returns a `[CANDIDATES]` list when ambiguous;
  `decision_trace` renders `[DECISION_TRACE]` with the server answer.
- Lessons: `capture_lesson`, `get_lessons`, `update_lesson`, `delete_lesson`,
  and the new `supersede_lesson` go to `/lessons` first and fall back to the
  events path only on 404 (stated with a `[PARTIAL]` line). `context()` and
  `session(action="ground")` render `[LESSONS_WARNING]` through one renderer
  (stored severity, relevance shown separately). Suggested-rule actions
  render typed `[SUGGESTED_RULES]` lines with `source_lesson_ids` and the
  native guidance snippet.
- Coordination: `context()` fetches the coordination inbox (skipped on the
  fast route) and `context()`/`init()` check in when a session id is
  present; `[COORDINATION]` lines prefix other-project notices with
  `[other project]`, add a `… N more` trailer, and are never auto-acked;
  `share` validates `kind` client-side.
- Hygiene: `[RULES_NOTICE]` now names the real refresh path
  (`contextstream-mcp update`, previewed by `help(action="editor_rules")`)
  instead of a phantom `generate_rules()` tool; the phantom `graph_decisions`
  entry left the light toolset; `memory_decisions` is reachable in
  consolidated mode; grounding hits with `superseded_by` are marked
  `stale=true, stale_reason="superseded"`; `HarnessId::ContextCode`
  (`contextcode`, `csc`, …) gets capability-aware teaching.

- Added the `feed` tool for ContextStream Context Feeds (list, ensure, get,
  update, archive, items, post, follow, unfollow, read, share, unshare,
  feedback, curate, runs, sources, ground) with a `feeds` bundle, typed
  client methods, and `[FEED]` lines plus structured `feed_items` in
  `session(action="ground")`. Feeds require a ContextStream deployment with
  `CONTEXTSTREAM_FEEDS_API_ENABLED`; the tool reports when the API is absent.

## 1.0.0

- Replaced the legacy TypeScript implementation with the canonical Rust MCP
  server while preserving public repository history.
- Added the MongoDB-free remote acceleration build.
- Added a dependency-free npm compatibility launcher with exact-version
  downloads, SHA-256 verification, atomic caching, offline reuse, and the
  `mcp-server`, `contextstream-mcp`, and `contextstream-hook` aliases.
- Added dual Streamable HTTP and npm stdio MCP Registry metadata.
- Minimized VCS capture to opaque checkout IDs, credential-free remotes,
  bounded/redacted subjects, and aggregate metadata; author identity and raw
  paths are not transmitted.
- Moved build, security, attestation, and release authority to this repository.
