# On or off by folder: shared cases

`cases.json` holds the cases every implementation of "is ContextStream on in
this folder, and why" must agree on. The Rust resolver
(`crates/mcp-session/src/active.rs`) runs it in
`crates/mcp-session/tests/active_cases.rs`. Another implementation (ContextCode,
in Go) runs the same file and must get the same `state` and `reason` for every
case, and the same `setting_source` and `setting_explicit` where a case states
them.

## The rules

The first that matches decides. The answer is for the checkout root, so a
subfolder and its root agree.

| # | Rule | Reason code |
|---|------|-------------|
| 1 | `CONTEXTSTREAM_ACTIVE` is `1`, `true`, `yes`, `on` (on) or `0`, `false`, `no`, `off` (off); case and surrounding spaces ignored. Any other value decides nothing. | `env` |
| 2 | A checkout config (`.contextstream/config.json`) says `"active": false` (the JSON boolean). `true` is ignored. | `repo_file` |
| 3 | The longest entry of this machine's list that covers the root. | `machine_list` |
| 3 | The list file is there and cannot be read: off. | `list_unreadable` |
| 4 | The root is linked to a project: on. | `linked_project` |
| 5 | The setting (below): `everywhere` is on, `projects` is off. | `setting_everywhere`, `setting_projects` |

**The setting** (rule 5) is the first of these that is there:

| Source (`setting_source`) | Where it is |
|---|---|
| `machine` | This machine's own choice: `active` in its list, `~/.contextstream/active.json`. |
| `account` | The account's choice as this machine last saw it: `active` in `~/.contextstream/active-account.json`. |
| `default` | Neither: `everywhere`. |

The rules read local files only. They never ask the API: `contextstream-mcp`
asks it at other times and keeps the answer in the account's file (see
[This machine's files](#this-machines-files)). An implementation that does not
ask still reads that file.

`setting_explicit` is true only when the source is `machine`: this machine
itself decided. What a machine states to the API follows it, not the source.
With only the account's choice, a folder that is on by the setting is reported
as on by default (the connect-time header says `default`, and a session init
states nothing about creating a project), so the API applies the account's
choice as it is now, not as this machine last saw it.

When the list cannot be read the setting is not known, whatever the account's
file says: this machine's own choice, which comes first, is in the list. The
folder is off (`list_unreadable`), and an implementation reports no setting and
no source (`null`), not `everywhere`.

**The root.** Resolve symbolic links in the folder first. Inside a Git checkout
(found by walking up to a `.git` directory or file, without running Git): the
nearest folder, from the folder up to the repository root, that has a
`.contextstream/config.json` or an entry of its own in `mappings.json`; else the
repository root. Outside Git: the nearest such folder below the home folder;
else the folder itself. The home folder and the filesystem root are never such
a folder.

A repository whose root is the home folder or the filesystem root (dotfiles
kept in Git) is not a checkout here: it would make every loose folder of the
machine one root, and `off` in one of them off in all. Folders under it are
found as outside Git; a repository of its own under it is a checkout as usual.

**Rule 2** reads the config of the root, of the repository root (above a linked
sub-package), for a Git worktree of the main checkout it belongs to, and then,
when the root has no config of its own, of the nearest folder above it that
has one (the same folder as in rule 4). The
home folder's `.contextstream/` is the machine's own state and is never read as
a checkout config.

**Rule 4.** A folder is linked when:

- its `.contextstream/config.json` has a `project_id` and a `workspace_id`
  (UUIDs), a `checkout_root` equal to the folder, and a
  `repository_fingerprint` equal to the content of
  `<git common dir>/contextstream/repository-id` (with
  `"checkout_identity_kind": "folder"`: of `.contextstream/folder-id`). The
  fingerprint in `.git` is never committed, so a config that came with a
  repository is not a link; or
- it has no config, and `~/.contextstream/mappings.json` has an entry whose
  `path` is exactly the folder, with a `project_id` and a matching
  `repository_fingerprint`; or
- it is the root of a Git worktree with no link of its own, and the main
  checkout is linked in one of those two ways; or
- none of those, the root has no `.contextstream/config.json` of its own, and
  the nearest folder above it that has one passes the checks of the first
  point for that folder (`link_source` is `parent_folder`). The walk goes up
  from the root's parent, past a repository root, and stops before the home
  folder and the filesystem root: their config never counts. That nearest
  config decides alone: when it does not pass, the root is not linked,
  whatever is farther up. `mappings.json` is not consulted for a parent.

This last point is what session start does: the nearest checkout config above
a folder is its scope, so a repository inside a linked folder works in that
folder's project. The root is still the repository, so list entries and `off`
address the repository itself.

A config that is there and does not pass decides alone: the mapping and the
folders above are not consulted.

## This machine's files

### The list: `~/.contextstream/active.json`

It holds this machine's own setting and its list of folders:

```json
{
  "version": 1,
  "active": "projects",
  "folders": [
    { "path": "/home/ada/clients/acme", "state": "off" },
    { "glob": "~/scratch/**", "state": "off" },
    { "path": "/home/ada/scratch/keep", "state": "on" }
  ]
}
```

- `active`: this machine's own choice, `everywhere` or `projects`. Absent:
  this machine has not chosen, and the account's file is consulted.
  `contextstream-mcp configure --active account` (and `setup --active
  account`) takes the key out again and leaves the folders and every other
  key as they are, so the machine follows its account's choice, else
  `everywhere`.
- Each entry has exactly one of `path` and `glob`, and a `state` of `on` or
  `off`. An entry with neither or both is ignored.
- A missing or empty file is the default. A file that is not a JSON object, or
  has an unknown `active` or `state`, is unreadable (`list_unreadable`).
- Any other key, at the top level or in an entry, decides nothing and is kept
  as it is when the file is written again. A top-level `account` is one of
  them: the account's choice is not kept here.
- Only a command the person runs writes this file: `contextstream-mcp on`,
  `off`, `configure --active` and setup, and ContextCode's `csc context on`
  and `off`. Nothing that runs by itself writes it (no hook, no background
  process, no refresh of the account's choice). No program takes a lock: each
  reads the file, changes it, and renames a new file into place, so a writer
  that ran by itself could write back a copy it read just before the person's
  `off`, and the folder would be on again.

### The account's choice: `~/.contextstream/active-account.json`

```json
{ "version": 1, "active": "projects", "read_at": "2026-12-17T10:00:00Z" }
```

- `active`: what the account chose in the dashboard, `everywhere` or
  `projects`, as `GET /api/v1/users/me/active` answered the last time this
  machine asked. `read_at`: when (RFC 3339; only shown, never compared).
  `version`: 1.
- It counts when it is a JSON object whose `active` is `everywhere` or
  `projects`. Anything else counts as never read, and the default applies
  (`setting_source` is `default`): a file that is missing, cannot be read, is
  not JSON or not an object, or whose `active` is missing or another value.
  Never off: the file is a copy of what the API said, and reading a broken copy
  as off would turn ContextStream off for people who never chose anything.
  `version`, `read_at` (missing, or not text) and any other key decide
  nothing.
- `contextstream-mcp` writes it after it asks the API: in `where`, `on`,
  `doctor`, `configure --active` and setup, and in the background after a
  session start in a folder that is on, at most once in six hours. An answer of
  `"active": null` (the account has not chosen) removes the file. No answer
  (the route is not there, the key is refused, no answer in time) changes
  nothing. Signing out, or saving another account's key, removes it.
- It is a file of its own because it is written by itself, from many sessions
  at once. Two writers at the same moment can lose one answer; the next
  question asks again. `contextstream-mcp` keeps its own record of when it
  last asked in `active-account-state.json`, which is not part of this
  contract.

Both files are written whole: to a new file in the same folder, renamed into
place. On Unix they are created with mode 0600.

**Comparing paths.** `\` is read as `/`. `~` and `~/…` expand to the home
folder. `.`, `..` and repeated separators are resolved as text. A path that
starts with a drive letter (`C:\…`) or a network share (`\\server\…`) compares
without regard to ASCII case; a leading `\\?\` is dropped. Other paths compare
exactly. A relative path matches nothing. Comparison is by whole folder names.

**What an entry covers.**

- A `path` entry covers its folder and everything under it. An entry for the
  home folder, a folder above it, or the filesystem root covers that folder
  alone: it never reaches every project under it.
- A `glob` entry is matched folder name by folder name: `*` matches any run of
  characters within one name, `?` exactly one character, and a name that is
  `**` any number of folders, including none. It covers the shortest leading
  part of the root that the whole pattern matches, and everything under it.
  A `glob` without `*` or `?` is a `path`.
- An entry is also compared with its symbolic links resolved (for a pattern,
  the part before the first wildcard).

**The longest match wins.** An entry's length is the number of folder names of
the root it covers (for a pattern, of that shortest leading part). At the same
length a `path` beats a `glob`, then `off` beats `on`, then the earlier entry
wins.

## The format of `cases.json`

```json
{
  "version": 1,
  "fixtures": { "<name>": { "dirs": [], "files": {}, "symlinks": {} } },
  "cases": [ { "name": "…", "note": "…", "expect": { "state": "off", "reason": "machine_list" } } ]
}
```

A case is one of two kinds.

**A case on disk** has `folder`. Build it in a new temporary folder, the
*base*, with its symbolic links resolved, outside any Git checkout, and with
no `.contextstream/config.json` in any folder above it:

1. Create `home/.contextstream/` in the base. `home` is the home folder.
2. For each name in `use`, in order, create that fixture; then the case's own
   `dirs`, `files` and `symlinks`. All paths are relative to the base.
   - `dirs`: folders to create.
   - `files`: path to content. A string is written as it is. Any other JSON
     value is written as JSON.
   - `symlinks`: link path to target path.
3. Write `home/.contextstream/active.json`: `list_raw` as it is when the case
   has one; else, when the case has `setting` or `list`,
   `{"version": 1, "active": <setting>, "folders": <list>}` (`active` left out
   without `setting`); else no file.
4. Write `home/.contextstream/active-account.json`: `account_raw` as it is
   when the case has one (text that need not be JSON); else `account` written
   as JSON (any JSON value, so a malformed one too); else no file. A case
   whose account file cannot be read at all puts a folder in its place
   (`dirs`).
5. Ask for `folder` with the home folder set to `home` and
   `CONTEXTSTREAM_ACTIVE` set to `env.CONTEXTSTREAM_ACTIVE` when the case has
   it, unset otherwise.

In every string of `files`, `list` and `list_raw`, and in `expect.entry`,
`{base}` stands for the base and `{home}` for `{base}/home`.

**A case on facts** has `facts` and touches no disk. It carries paths of
another system (Windows) and the order of the rules:
`facts.root` is the root, `facts.home` the home folder, `facts.linked` whether
the root is linked, `facts.repo_file_off` whether a checkout config says
`"active": false`. `env`, `setting`, `list` and `list_raw` mean the same, and
`account` and `account_raw` give the text of the account file, read as that
file is read. Entries are compared as text only.

**`expect`**

- `state`: `on` or `off`. Required.
- `reason`: the reason code. Required.
- `root`: the root that was used, relative to the base (cases on disk).
- `entry`: the `path` or `glob` of the entry that matched, as written in the
  list.
- `link_source`: `link_file`, `worktree`, `mapping` or `parent_folder`.
- `setting_source`: `machine`, `account` or `default`; `null` when the setting
  is not known (this machine's list cannot be read). Checked only where a case
  states it.
- `setting_explicit`: whether this machine itself chose the setting (the
  source is `machine`). Checked only where a case states it.
- `unverified_link`: whether the root (or, when it has no config of its own,
  the nearest folder above it that has one) has a checkout config that names a
  project and does not pass the checks of rule 4. Such a folder is not linked
  (the state and reason follow from the other rules); an implementation
  reports the file so it can say why.

The cases on disk use POSIX paths and symbolic links; the Rust test runs them
on Unix only and the cases on facts everywhere.
