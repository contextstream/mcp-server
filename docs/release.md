# Release process

Releases go only through the maintainers' release controller: their own release tooling, outside this repository. A
run goes end to end with no person in the loop. The logic in this repository lives in:

- `scripts/release/mcp_release.py`: plan, assemble, publish, verify, the hosted wait and the bucket probe;
- `scripts/release/gate.sh`: the gate;
- `scripts/release/build.sh`: the builds.

GitHub Actions does not run releases. The old `.github/workflows/release.yml` is kept only for its tests. A pushed
`v*` tag still starts an Actions run of it, which fails in its first job within seconds and publishes nothing; ignore
it.

## Cutting a release

Merge a "prepare MCP X.Y.Z" change to `main`. It needs:

- the same stable version in `Cargo.toml`, `package.json` and `server.json`;
- a `## X.Y.Z` section in `CHANGELOG.md`, which becomes the GitHub release notes.

The merge prepares the release; it does not start it. A push to `main` starts nothing: a maintainer starts the
release run from the release tooling, on `main`, with mode `release`. Until that run is started, nothing is published,
so after merging the release commit, ask a maintainer who can start it. The run releases what `main` holds when it
starts.

```mermaid
flowchart TD
  M["merge to main<br/>(prepare MCP X.Y.Z)"] --> S["a maintainer starts the release run<br/>(mode release, on main)"]
  S --> P{"plan<br/>is vX.Y.Z out on<br/>every channel?"}
  P -- "yes" --> N["nothing to do"]
  P -- "no, the bucket already holds<br/>the complete bundle" --> F["fetch the bundle from the bucket"]
  P -- "no" --> G1["gate: rust<br/>fmt, clippy, tests, smoke"]
  P -- "no" --> G2["gate: checks<br/>audit, deny, contract,<br/>boundary, script and npm tests"]
  P -- "no" --> B["six builds in parallel<br/>linux x64 / x64-accel / arm64,<br/>windows x64, darwin arm64 / x64"]
  G1 --> A["assemble<br/>SBOM, version.json, checksums.txt"]
  G2 --> A
  B --> A
  A --> T["annotated tag vX.Y.Z"]
  F --> T
  T --> R["bucket mcp/vX.Y.Z (immutable),<br/>then mcp/latest"]
  R --> D["GitHub draft release<br/>with the nine assets"]
  D --> NPM["npm @contextstream/mcp-server"]
  NPM --> REG["MCP Registry<br/>io.github.contextstream/mcp-server"]
  REG --> L["GitHub release published as Latest"]
  L --> V["verify every channel from outside"]
  L -. "noticed within about 5 min" .-> PD["private deployment:<br/>verifies the release, builds and smoke-tests<br/>the gateway image, pins it and rolls it"]
  PD --> H["mcp.contextstream.io/health<br/>reports X.Y.Z"]
  V --> W["hosted job waits for /health"]
  H --> W
```

### Jobs

1. **plan** (2 CPUs, a few seconds) reads the version at `main`'s head and checks what every public channel
   holds for it: npm, the MCP Registry, the GitHub release, the release bucket's `mcp/vX.Y.Z/` and `mcp/latest/`.
   - A version that is out everywhere ships nothing, so a run started on an already released version costs one small job.
   - A version older than npm `latest` is refused.
   - If tag `vX.Y.Z` exists, the tag's commit is the release, whatever `main` holds since.
2. **gate** runs two parts side by side.
   - `rust` (32 CPUs): `cargo fmt --check`, clippy with `-D warnings`, `cargo test --workspace --all-targets`, the debug
     build and its account-connection smoke.
   - `checks` (8 CPUs): `cargo audit`, `cargo deny`, the release contract and version resolution, the public
     boundary, the `.github/scripts` and `scripts/release` tests, the adoption and grounding tests, and `npm test`.
   - Tools are pinned by sha256.
3. **build** makes the six binaries in parallel, one runner each (16 CPUs).

   | Binary | How it is built | How it is checked |
   |---|---|---|
   | `linux-x64`, `linux-x64-remote-acceleration` | cargo-zigbuild against glibc 2.28 | `--version` runs; the newest glibc symbol it needs is 2.28 or older |
   | `linux-arm64` | cargo-zigbuild against glibc 2.28, cross-built on x86_64 | `--version` runs under qemu-aarch64; the newest glibc symbol it needs is 2.28 or older |
   | `win-x64.exe` | cargo-xwin (MSVC CRT and SDK) | `--version` runs under Wine |
   | `darwin-arm64`, `darwin-x64` | cross-built (next section) | `mcp_release.py macho-check` |

   `macho-check` verifies:
   - the linked libraries: exactly CoreFoundation, CoreServices, SystemConfiguration, libSystem and libiconv;
   - the minimum macOS: 11.0 on arm64 and 10.12 on x64, Rust's defaults;
   - the code signature on arm64;
   - the version string.
4. **publish** (4 CPUs) assembles the bundle, then does the following in this order:
   1. Assembles the bundle with syft and the release contract: `sbom.spdx.json` (the crates in `Cargo.lock`, under `contextstream-mcp` and the release version), `version.json` and `checksums.txt`.
      Or, on a resume, fetches the bundle from the release bucket.
      Either way it first prints one digest over the six binaries, and a run that was told which digest to expect
      stops here when it finds another ("A release reuses its dry run's build", below).
   2. Pushes the annotated tag `vX.Y.Z`.
   3. Writes the release bucket's `mcp/vX.Y.Z/`, with `version.json` last, then `mcp/latest/`. Every object is read back.
   4. Creates a GitHub draft with the nine assets and checks their sha256 digests.
   5. Publishes to npm with `--provenance=false`.
   6. Publishes to the MCP Registry: the GitHub token is exchanged for a registry token, which must grant
      `io.github.contextstream/*`, and `server.json` is posted as committed.
   7. Publishes the GitHub release as Latest.
   8. Checks every channel from outside:
      - npm `latest` and its integrity against `npm pack`;
      - a fresh `npm install` that downloads and runs the binary from the release bucket;
      - `npm audit signatures`;
      - the registry entry is active and latest;
      - GitHub Latest and its asset digests;
      - all nine files under the release bucket's `vX.Y.Z/` and `latest/`.
5. **hosted** waits up to 75 minutes for `https://mcp.contextstream.io/health` to report the version.
   - The private deployment notices the new GitHub Latest on its own, within about 5 minutes. It verifies the release
     identity, builds and smoke-tests the gateway image, pins it and rolls it.
   - This repository never dispatches a private deployment.

### The darwin cross-build

No macOS runner is used, so `build.sh` makes a macOS SDK root without Apple's SDK. It holds:

- the macOS libc headers and `libSystem.tbd` that Zig ships (no other part of Zig is used);
- the stubs in `scripts/release/macos-link-stubs` for the three frameworks and `libiconv`;
- the header shims in that directory's `include/`.

Ubuntu's clang compiles the C dependencies (jemalloc, aws-lc, ring) and ld64.lld links against that root. The
tool path is fixed, so the compile cache hits across runs.

The binaries import no symbol that 1.0.29's Mac-built ones did not, with no weak imports and the same libraries and
compatibility versions. The only difference is the SDK version recorded in the binary: 14.0, against 27.0 from the
Mac. If a dependency update needs a framework symbol that is not stubbed yet, the link fails; see the stubs'
README.

## Dry run

A maintainer starts it from the release tooling on `main`, with mode `dry-run`.

It gates, builds and assembles the bundle, runs `npm publish --dry-run` and `mcp-publisher validate`, and publishes
nothing. Dispatched on `main`, it also proves the bucket key: it puts, lists, reads and deletes a probe object under
`mcp/.release-probe/` (`mcp_release.py bucket-probe`). Any run that is not a clean checkout of `main` is a dry run,
whatever mode it asks for: a branch, or a local run with a patch.

## A release reuses its dry run's build

The six binaries build from the checkout without `.git` (`gate.Dockerfile`, stages `tree` and `build`). Two checkouts
of one commit are the same files outside `.git`, so on the release builder the build step of a commit that was just
built comes from the builder's cache: a release started after a dry run of the same commit exports the binaries the
dry run built and checked, byte for byte, instead of compiling them again. The step is reused only while everything
it is built from is the same: the tree, `gate.Dockerfile`, the Rust toolchain, and the stage's three arguments
(`ARTIFACT`, `VERSION`, `SOURCE_DATE_EPOCH`, which is the commit's time). `scripts/release/test_gate_dockerfile.py`
pins the two stages as text, because one more argument or one more flag on a copy would end the reuse without any
failure.

Reuse is the builder's choice, not a promise. A build that missed the cache makes other bytes: the darwin and Windows
binaries do not build reproducibly. So a release can be held to its dry run's binaries:

1. A maintainer starts the dry run and lets it pass.
2. Its assemble step prints one sha256 over the six binaries, as
   `{"at": ..., "binaries": "<64 hex digits>", "stage": "assemble"}`. In a directory that holds the six,
   `sha256sum contextstream-mcp-* | LC_ALL=C sort | sha256sum` prints the same.
3. The maintainer starts the release with that digest as the expectation (`mcp_release.py assemble --expect-binaries
   <digest>`; the release tooling passes it through). The assemble line of that run then carries `"expected"` too:
   that field is the proof that the expectation arrived.

With an expectation, `assemble` refuses any other six binaries before it writes a file, and long before the tag, the bucket,
GitHub, npm or the registry are touched: the run publishes nothing. A resume, which takes its bundle from the bucket
(`fetch-bundle`), compares the six binaries the bucket serves in the same way.

- **The expectation is exactly 64 lowercase hex digits.** Anything else that is passed (a blank value, a space or a
  line end around the digest, upper case, 63 or 65 digits, a prefix) is refused. It is never read as "no check".
- **Without an expectation** nothing is compared: the release ships what it built, as every release did until 1.0.77.
- **After a refusal** the message says how to go on. A run started again with the same expectation is refused again
  when the cause was a build that missed the cache, because the builder now holds the refused run's build. Either
  start the release without an expectation (it ships what it builds, checked as every release is), or start a new dry
  run and give the release the digest that dry run prints.
- **A fallback build can never meet an expectation.** When the release builder cannot be reached and a binary is
  built elsewhere, that build has no cache to come from. Do not give an expectation to such a run.

Every JSON line the script prints carries `"at"`, the UTC time of day it was written (no date), and so does each
`ok`/`FAIL` line of the outside verification, so a run's log tells how long each step took. An `::error` annotation
and the output of the programs the script runs (cargo, npm, syft) carry no time.

## Re-running after a failure

Fix the cause on `main`, then have the release run started again from the release tooling with mode `release`. Nothing
needs cleaning up first.

Every step skips what is already done with the same bytes, and stops at different bytes:

- **The tag** fixes the commit. Later commits on `main` are not released until the next version.
- **The bucket's `mcp/vX.Y.Z/` with its `version.json`** marks a complete bundle. A re-run builds nothing and publishes those
  bytes. The builds are not byte-reproducible, so this is what keeps a resume consistent.
  - Before `version.json` is written, a re-run may replace a partial upload. Once npm has the version it may not.
- **npm, the registry entry, GitHub assets and bucket objects** that already exist must match, or the run stops.
- **`mcp/latest/`** never moves to an older version.
- **An expectation that was not met** published nothing, so nothing is half done: see "After a refusal" above.

A bad artifact that is already public is never replaced: fix forward with the next patch version.

## Secrets

These are secrets of the release tooling, limited to this repository, branch `main` and the release workflow. The publish step of a release gets them, and the bucket probe of a dry run on
`main` gets the three bucket ones. None is printed, written to a file or passed on a command line.

Until the release tooling's three bucket secrets and its probe step are renamed to these names, `mcp_release.py`
reads each secret under its former name when the new one is not set, and runs the probe under its former name too.

| Secret | Used for |
|---|---|
| `MCP_RELEASE_GITHUB_TOKEN` | Pushing the tag, the GitHub release and its assets, and the MCP Registry login. It must be an org Owner's token, because the registry grants `io.github.contextstream/*` only to Owners. |
| `MCP_RELEASE_NPM_TOKEN` | `npm publish` of `@contextstream/mcp-server`. It must publish without a one-time password: a granular token with "bypass 2FA" and write access to the package. |
| `MCP_RELEASE_BUCKET_URL` | The S3 endpoint and bucket of the release bucket. |
| `MCP_RELEASE_BUCKET_ACCESS_KEY_ID`, `MCP_RELEASE_BUCKET_SECRET_ACCESS_KEY` | The S3 pair of an account-owned API token limited to object read and write on that one bucket. |

## Timings (MCP 1.0.30, 2026-10-26)

| Step | Time |
|---|---|
| plan | 3 s |
| gate | rust 2 min 28 s, checks 17 s, side by side |
| builds | linux x64 4 min 26 s, x64-accel 4 min 1 s, arm64 4 min 53 s, Windows 4 min 32 s; darwin 6 min 38 s (arm64) and 6 min 58 s (x64) cold, 3 min 38 s with the compile cache |
| tag | 1 s |
| release bucket | 67 s, including the wait for the public route |
| GitHub draft with nine assets | 12 s |
| npm publish until readable | 86 s |
| MCP Registry | 2 s |
| GitHub Latest | 1 s |
| outside verification | 19 s |
| GitHub Latest to the gateway pin | 5 min 22 s |
| gateway pin to `/health` reporting the version | 15 min 37 s, including one retry of the deployment's own release |

- **Merge to every public channel:** about 11 minutes of pipeline time. The 1.0.30 run also waited 43 minutes for a
  new npm token, which is not counted here.
- **Merge to a live gateway:** about 32 minutes.
- **The manual process before:** 66 minutes (1.0.29) to every channel and about 90 minutes to the gateway, with an
  operator for the darwin builds, npm 2FA, the registry login and the gateway roll.
