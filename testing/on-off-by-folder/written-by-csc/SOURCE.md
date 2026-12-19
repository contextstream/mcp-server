# Files written by ContextCode (csc)

These are the exact bytes `csc context on` and `csc context off` write to
`~/.contextstream/active.json`, copied from the contextcode repository:
`internal/contextstream/testdata/onoff/written-by-csc/` at commit `cfc9c3eb8`
(branch `feat/on-off-by-folder`). A test there fails when csc's writer stops
producing them.

`crates/mcp-session/tests/active_written_by_csc.rs` reads each one with this
repository's reader, so the two programs cannot drift apart on the file they
share. When csc's files change, copy them again and update the commit above.
