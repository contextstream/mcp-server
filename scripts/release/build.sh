#!/usr/bin/env bash
# Build and check one release binary (the release workflow's build job).
#
#   scripts/release/build.sh <artifact> <version>
#
# Writes out/<artifact> in the repository root. The three Linux binaries build on x86_64 with cargo-zigbuild against glibc
# 2.28, so they start on RHEL 8, Debian 10 and anything newer whatever glibc this machine has; x64 is run here and arm64
# under qemu-aarch64, and each is refused when it needs a newer glibc. Windows builds with cargo-xwin (MSVC CRT and SDK, license accepted by
# the owner) and is run once under Wine. The darwin binaries build with clang and ld64.lld against an SDK root made
# from Zig's macOS libc headers and the stubs in scripts/release/macos-link-stubs (no macOS runner is used)
# and are checked structurally, since Linux cannot run them. Every tool download is pinned by sha256. SOURCE_DATE_EPOCH comes from the workflow.
set -euo pipefail

artifact=${1:?artifact}
version=${2:?version}
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

ZIG_VERSION=0.14.1
ZIG_SHA256=24aeeec8af16c381934a6cd7d95c807a8cb2cf7df9fa40d359aa884195c4716c
ZIG_DIR=zig-x86_64-linux-$ZIG_VERSION
ZIGBUILD_VERSION=v0.24.0
ZIGBUILD_SHA256=52be2cb85ad3875682564a29bac1832b2ab3db68b1c504765c92d5249cc9b96f
XWIN_VERSION=v0.23.1
XWIN_SHA256=c492c6dfb7e5ac0eee586b796e0fc950ba13077e7f0bbb046f445d71790d5360
# The oldest glibc a Linux binary must start on, which makes it the newest one it may need: 2.28 is RHEL 8 and Debian 10.
# Until 1.0.82 it was 2.39, the release machine's own (Ubuntu 24.04), and the binaries did not start on Debian 12 (2.36),
# Ubuntu 22.04 (2.35), RHEL 9 or Amazon Linux 2023 (2.34).
GLIBC_FLOOR=2.28
# glibc_within_floor NEWEST: whether a binary whose newest glibc symbol is NEWEST starts on glibc $GLIBC_FLOOR.
glibc_within_floor() { [ -n "$1" ] && [ "$(printf '%s\n%s\n' "$1" "$GLIBC_FLOOR" | sort -V | tail -1)" = "$GLIBC_FLOOR" ]; }

features=()
exe=contextstream-mcp
case "$artifact" in
  contextstream-mcp-linux-x64) target=x86_64-unknown-linux-gnu; kind=linux ;;
  contextstream-mcp-linux-x64-remote-acceleration)
    target=x86_64-unknown-linux-gnu; kind=linux; features=(--features remote-acceleration) ;;
  contextstream-mcp-linux-arm64) target=aarch64-unknown-linux-gnu; kind=linux ;;
  contextstream-mcp-win-x64.exe) target=x86_64-pc-windows-msvc; kind=windows; exe=contextstream-mcp.exe ;;
  contextstream-mcp-darwin-arm64) target=aarch64-apple-darwin; kind=darwin; export MACOSX_DEPLOYMENT_TARGET=11.0 ;;
  contextstream-mcp-darwin-x64) target=x86_64-apple-darwin; kind=darwin; export MACOSX_DEPLOYMENT_TARGET=10.12 ;;
  *) echo "build.sh: unknown artifact $artifact" >&2; exit 2 ;;
esac

log() { echo "build.sh: $*"; }
# A fixed path: the darwin build's linker and SDK paths are part of every compile command, so a fresh temporary
# directory per run would miss the compile cache for every crate.
tools=$HOME/.cache/mcp-release-build-tools
rm -rf "$tools" && mkdir -p "$tools"
trap 'rm -rf "$tools"' EXIT

# fetch URL SHA256 FILE [URL...]: download from the first source that delivers the file with the pinned digest, in the order
# given. The digest of the complete file decides, never the source. Two rounds give up on a source that is slow (under
# FETCH_MIN_SPEED bytes a second for FETCH_SLOW_AFTER seconds) and go on with the next one; the last round takes a slow one too.
# What arrived is kept and continued, so a cut-off download is not lost; a complete file with another digest is thrown away and
# that source starts from zero.
FETCH_MIN_SPEED=${FETCH_MIN_SPEED:-500000}
FETCH_SLOW_AFTER=${FETCH_SLOW_AFTER:-15}
fetch() {
  local sha=$2 file=$3 round url code
  local -a pace
  local -a sources=("$1" "${@:4}")
  rm -f "$file"
  for round in 1 2 3; do
    for url in "${sources[@]}"; do
      pace=(--speed-limit "$FETCH_MIN_SPEED" --speed-time "$FETCH_SLOW_AFTER")
      [ "$round" -lt 3 ] || pace=()
      code=0
      curl -fsSL --connect-timeout 10 --max-time 600 "${pace[@]}" -C - -o "$file" "$url" || code=$?
      if [ -s "$file" ] && echo "$sha  $file" | sha256sum -c --status -; then return 0; fi
      # 18 and 28: cut off or too slow, the piece is good for the next attempt. Anything else, a complete file with the
      # wrong digest included: nothing of it is kept.
      case "$code" in
        18|28) log "round $round: ${url%%\?*} was cut off or too slow (curl $code), $(stat -c %s "$file" 2>/dev/null || echo 0) bytes so far" ;;
        *) log "round $round: ${url%%\?*} did not deliver the pinned file (curl $code)"; rm -f "$file" ;;
      esac
    done
    sleep "$round"
  done
  log "no source delivered $(basename "$file") with sha256 $sha" >&2
  return 1
}
# fetch_zig SHA256 FILE. Zig's own site is slow at times and asks automatic downloads to use its mirrors (https://ziglang.org/download/community-mirrors.txt).
fetch_zig() {
  local name=$ZIG_DIR.tar.xz
  fetch "https://zig.squirl.dev/$name" "$1" "$2" "https://zig.chainsafe.dev/$name" "https://pkg.hexops.org/zig/$name" \
    "https://zigmirror.com/$name" "https://ziglang.org/download/$ZIG_VERSION/$name"
}

rustup target add --toolchain "$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)" "$target" >/dev/null

case "$kind" in
  linux)
    # Every Linux binary, x64 too: cargo-zigbuild compiles the C dependencies and links with Zig, against glibc
    # $GLIBC_FLOOR (the .$GLIBC_FLOOR target suffix). The machine's own compiler would link against the machine's own
    # glibc, and the binary would need that one or a newer.
    [ "$(uname -m)" = x86_64 ] || { echo "build.sh: $target builds on x86_64 (the pinned Zig is the x86_64 one)" >&2; exit 2; }
    [ "$target" = x86_64-unknown-linux-gnu ] || cross=1
    fetch_zig "$ZIG_SHA256" "$tools/zig.tar.xz"
    tar -xJf "$tools/zig.tar.xz" -C "$tools"
    fetch "https://github.com/rust-cross/cargo-zigbuild/releases/download/$ZIGBUILD_VERSION/cargo-zigbuild-x86_64-unknown-linux-musl.tar.xz" \
      "$ZIGBUILD_SHA256" "$tools/zigbuild.tar.xz"
    tar -xJf "$tools/zigbuild.tar.xz" -C "$tools"
    # Zig links it: a linker the environment sets for Linux targets (clang with mold, in RUSTFLAGS) is for native builds.
    # x64 is this machine's own target, so what the environment sets for that target alone is dropped too.
    target_variable=CARGO_TARGET_$(echo "${target//-/_}" | tr 'a-z' 'A-Z')
    env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u "${target_variable}_LINKER" -u "${target_variable}_RUSTFLAGS" \
      PATH="$tools/$ZIG_DIR:$tools/cargo-zigbuild-x86_64-unknown-linux-musl:$PATH" \
      cargo zigbuild --locked --release --package mcp-server --target "$target.$GLIBC_FLOOR" "${features[@]}"
    ;;
  windows)
    command -v lld-link >/dev/null && { command -v wine64 >/dev/null || [ -x /usr/lib/wine/wine64 ]; } || {
      sudo apt-get update -qq
      sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends clang lld llvm nasm wine64 >/dev/null
    }
    fetch "https://github.com/messense/cargo-xwin/releases/download/$XWIN_VERSION/cargo-xwin-$XWIN_VERSION.x86_64-unknown-linux-musl.tar.gz" \
      "$XWIN_SHA256" "$tools/xwin.tgz"
    tar -xzf "$tools/xwin.tgz" -C "$tools"
    export PATH="$tools:$PATH" XWIN_ACCEPT_LICENSE=1
    # Two builds of one commit differed in the Windows binary alone (MCP 1.0.160 and 1.0.161), so a release could not
    # be checked against its dry run. Measured on 2026-12-07: the linker writes a debug record ("RSDS", an id, the PDB's
    # name) into .rdata, and the id is new at every link; with /Brepro alone the id and the header's timestamp become a
    # hash of the PDB, whose content differs from build to build as well. No PDB is shipped (strip = true), so none is
    # made: /DEBUG:NONE after rustc's own /DEBUG, and /Brepro makes the timestamp a hash of the file's own content.
    # cargo-xwin adds its own flags to this variable.
    export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="${CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS:+$CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS }-C link-arg=/DEBUG:NONE -C link-arg=/Brepro"
    cargo xwin build --locked --release --package mcp-server --target "$target"
    ;;
  darwin)
    # A macOS SDK root made without Apple's SDK: the libc headers and libSystem stub that Zig ships (we use no other
    # part of Zig), the framework and libiconv stubs of scripts/release/macos-link-stubs, and its header shims for what
    # Zig lacks. Stock LLVM from Ubuntu compiles the C dependencies (clang) and links (ld64.lld) against it.
    compgen -G '/usr/lib/llvm-*/bin/ld64.lld' >/dev/null && compgen -G '/usr/lib/llvm-*/bin/llvm-ar' >/dev/null || {
      sudo apt-get update -qq
      sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends clang lld llvm >/dev/null
    }
    # Ubuntu installs ld64.lld only under its LLVM directory; clang from the same directory finds it.
    llvm_bin=$(dirname "$(ls /usr/lib/llvm-*/bin/ld64.lld | sort -V | tail -1)")
    export PATH="$llvm_bin:$PATH"
    fetch_zig "$ZIG_SHA256" "$tools/zig.tar.xz"
    tar -xJf "$tools/zig.tar.xz" -C "$tools"
    zig_libc=$tools/$ZIG_DIR/lib/libc
    stubs=$root/scripts/release/macos-link-stubs
    sdk=$tools/MacOSX.sdk
    mkdir -p "$sdk/usr/include" "$sdk/usr/lib" "$sdk/System/Library/Frameworks"
    [ -d "$zig_libc/include/any-macos-any/sys" ] || { echo "build.sh: zig $ZIG_VERSION has no macOS headers" >&2; exit 1; }
    cp -R "$zig_libc/include/any-macos-any/." "$sdk/usr/include/"
    arch_headers=$zig_libc/include/${target%%-*}-macos-none
    [ ! -d "$arch_headers" ] || cp -R "$arch_headers/." "$sdk/usr/include/"
    libsystem=$(find "$zig_libc" -name libSystem.tbd | head -1)
    [ -s "$libsystem" ] || { echo "build.sh: zig $ZIG_VERSION has no libSystem.tbd" >&2; exit 1; }
    cp "$libsystem" "$sdk/usr/lib/libSystem.tbd"
    ln -s libSystem.tbd "$sdk/usr/lib/libc.tbd"
    ln -s libSystem.tbd "$sdk/usr/lib/libm.tbd"
    cp "$stubs/usr/lib/libiconv.tbd" "$sdk/usr/lib/libiconv.tbd"
    cp -R "$stubs/System/Library/Frameworks/." "$sdk/System/Library/Frameworks/"
    (cd "$stubs/include" && find . -type f -name '*.h') | while read -r header; do
      [ -e "$sdk/usr/include/$header" ] || install -D -m 0644 "$stubs/include/$header" "$sdk/usr/include/$header"
    done
    printf '{"CanonicalName": "macosx14.0", "DisplayName": "macOS 14.0", "Version": "14.0", "MaximumDeploymentTarget": "14.0.99"}\n' \
      > "$sdk/SDKSettings.json"
    triple=${target%%-*}-apple-macos$MACOSX_DEPLOYMENT_TARGET
    triple=${triple/aarch64-/arm64-}
    # One driver for compiling and linking (configure scripts link test programs with CC): clang, with ld64.lld.
    # -Wl,-S: no debug map (N_OSO stabs) in the linked file. With LTO, rustc hands the linker the C objects of ring and
    # jemalloc from copies of their rlibs in a temporary directory, target/<target>/release/deps/rustcXXXXXX, named anew
    # each build. ld64.lld writes each object's path into the debug map and makes LC_UUID a hash of the whole file;
    # rustc's strip then drops the map but keeps the UUID, and the code signature covers it. Without -S every build of
    # one commit (MCP 1.0.131 included) had another UUID, so other bytes; the stripped binary is otherwise the same.
    printf '#!/bin/sh\nexec clang --target=%s -isysroot %s -fuse-ld=lld -Wl,-S -Wno-unused-command-line-argument "$@"\n' \
      "$triple" "$sdk" > "$tools/darwin-cc"
    chmod 0755 "$tools/darwin-cc"
    underscored=${target//-/_}
    upper=$(echo "$underscored" | tr 'a-z' 'A-Z')
    export SDKROOT=$sdk "CC_$underscored=$tools/darwin-cc" "AR_$underscored=llvm-ar" "RANLIB_$underscored=llvm-ranlib" \
      "CARGO_TARGET_${upper}_LINKER=$tools/darwin-cc"
    unset RUSTFLAGS
    log "$(clang --version | head -1), $(ld64.lld --version | head -1), $triple"
    cargo build --locked --release --package mcp-server --target "$target"
    ;;
esac

binary=target/$target/release/$exe
test -s "$binary"
mkdir -p out
install -m 0755 "$binary" "out/$artifact"

case "$kind" in
  linux)
    if [ -n "${cross:-}" ]; then
      # A cross-built binary runs under qemu-user with the target's own C runtime; its symbols are read by llvm-objdump.
      command -v qemu-aarch64 >/dev/null && [ -d /usr/aarch64-linux-gnu/lib ] || {
        log "installing qemu-user and the arm64 C runtime"
        sudo DEBIAN_FRONTEND=noninteractive apt-get update -qq
        sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends qemu-user libc6-arm64-cross llvm >/dev/null
      }
      shown=$(qemu-aarch64 -L /usr/aarch64-linux-gnu "out/$artifact" --version 2>&1 | tail -1)
      [ "$shown" = "contextstream-mcp $version" ] || { echo "build.sh: qemu-aarch64 printed [$shown]" >&2; exit 1; }
      log "qemu-aarch64: $shown"
      objdump=$(command -v llvm-objdump || ls /usr/lib/llvm-*/bin/llvm-objdump | sort -V | tail -1)
    else
      python3 .github/scripts/release_contract.py verify-binary "out/$artifact" "$version"
      objdump=objdump
    fi
    newest=$("$objdump" -T "out/$artifact" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
    glibc_within_floor "$newest" || {
      echo "build.sh: $artifact needs glibc $newest, above the $GLIBC_FLOOR floor: it would not start on glibc $GLIBC_FLOOR" >&2; exit 1; }
    log "$artifact needs glibc $newest at most (floor $GLIBC_FLOOR)"
    ;;
  windows)
    # Ubuntu 24.04's wine64 package leaves its 64-bit loader off PATH, and its `wine` may need the 32-bit one.
    export WINEDEBUG=-all WINEPREFIX=$tools/wine
    shown=""
    for wine in /usr/lib/wine/wine64 wine64 wine; do
      command -v "$wine" >/dev/null || continue
      shown=$("$wine" "out/$artifact" --version 2>&1 | tr -d '\r' | tail -1) || true
      [ "$shown" = "contextstream-mcp $version" ] && break
      log "$wine printed [$shown]"
    done
    [ "$shown" = "contextstream-mcp $version" ] || { echo "build.sh: wine printed [$shown]" >&2; exit 1; }
    log "wine: $shown"
    log "DLLs: $(objdump -p "out/$artifact" | awk '/DLL Name/{print $3}' | sort | tr '\n' ' ')"
    ;;
  darwin)
    python3 scripts/release/mcp_release.py macho-check "out/$artifact" --version "$version"
    ;;
esac
log "$artifact $(sha256sum "out/$artifact" | cut -d' ' -f1) OK"
