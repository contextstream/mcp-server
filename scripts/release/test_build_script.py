#!/usr/bin/env python3
"""scripts/release/build.sh: every Linux binary starts on glibc 2.28 (RHEL 8, Debian 10) and on anything newer.

A binary needs the glibc it was linked against, or a newer one. Until 1.0.82 the two x64 binaries were built natively on
the release machine (Ubuntu 24.04, glibc 2.39), so they did not start on Debian 12 (2.36), Ubuntu 22.04 (2.35), RHEL 9 or
Amazon Linux 2023 (2.34). All three Linux binaries are built with cargo-zigbuild, which links against the glibc named in
the target's suffix whatever the machine has, and each is refused when it needs a newer one.

The script is pinned as text, as gate.Dockerfile is: a native `cargo build` back in the Linux branch, or a raised floor,
passes every check on the release machine and fails only on a user's."""
import hashlib
import http.server
import re
import subprocess
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BUILD = ROOT / "scripts" / "release" / "build.sh"
DOCS = ROOT / "docs" / "release.md"
FLOOR = "2.28"
LINUX = {
    "contextstream-mcp-linux-x64": "x86_64-unknown-linux-gnu",
    "contextstream-mcp-linux-x64-remote-acceleration": "x86_64-unknown-linux-gnu",
    "contextstream-mcp-linux-arm64": "aarch64-unknown-linux-gnu",
}
ZIGBUILD = 'cargo zigbuild --locked --release --package mcp-server --target "$target.$GLIBC_FLOOR" "${features[@]}"'


def linux_branches(text):
    """The Linux branch of the build `case "$kind"` and of the check one: each from `  linux)` to its own `    ;;`."""
    found = re.findall(r"^  linux\)\n(.*?)^    ;;$", text, re.S | re.M)
    if len(found) != 2:
        raise AssertionError("build.sh has %d Linux branches, not a build and a check" % len(found))
    return found


def commands(block):
    """`block` without its comment lines."""
    return "\n".join(line for line in block.splitlines() if not line.lstrip().startswith("#"))


def within_floor(text, newest, floor=FLOOR):
    """What build.sh's own glibc_within_floor says about a binary that needs glibc `newest`."""
    match = re.search(r"^glibc_within_floor\(\) \{.*\}$", text, re.M)
    if not match:
        raise AssertionError("build.sh has no one-line glibc_within_floor()")
    script = 'GLIBC_FLOOR=%s\n%s\nglibc_within_floor "$1"' % (floor, match.group(0))
    return subprocess.run(["bash", "-c", script, "bash", newest]).returncode == 0


class LinuxBuild(unittest.TestCase):
    def test_the_floor_is_glibc_2_28(self):
        self.assertEqual(re.findall(r"^GLIBC_FLOOR=(\S+)$", BUILD.read_text(), re.M), [FLOOR])

    def test_the_three_linux_binaries_are_the_linux_kind(self):
        text = BUILD.read_text()
        for artifact, target in LINUX.items():
            with self.subTest(artifact=artifact):
                self.assertRegex(text, r"(?m)^  %s\)\s+target=%s; kind=linux\b" % (re.escape(artifact), re.escape(target)))
        self.assertEqual(text.count("kind=linux"), len(LINUX))

    def test_every_linux_binary_is_built_with_cargo_zigbuild_against_the_floor(self):
        build, _ = linux_branches(BUILD.read_text())
        build = commands(build)
        # One build command for the three, and never the machine's own compiler and glibc.
        self.assertEqual(build.count(ZIGBUILD), 1)
        self.assertEqual(len(re.findall(r"\bcargo (?:\S+ )?build\b|\bcargo zigbuild\b", build)), 1)
        # Zig and cargo-zigbuild come from pinned downloads.
        for pin in ('"$ZIG_SHA256"', '"$ZIGBUILD_SHA256"'):
            self.assertIn(pin, build)
        # A linker the environment sets for a native build is not Zig: it is dropped for whichever target is built.
        self.assertIn("-u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS", build)
        self.assertNotIn("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", build)

    def test_every_linux_binary_is_checked_against_the_floor(self):
        _, check = linux_branches(BUILD.read_text())
        # At the branch's own level: not inside the if that tells a cross-built binary from one this machine runs.
        own_level = [line[4:] for line in commands(check).splitlines() if re.match(r"    \S", line)]
        newest = [line for line in own_level if line.startswith("newest=")]
        self.assertEqual(len(newest), 1)
        self.assertIn("-T \"out/$artifact\" | grep -o 'GLIBC_[0-9.]*'", newest[0])
        refusal = [line for line in own_level if line.startswith('glibc_within_floor "$newest" || {')]
        self.assertEqual(len(refusal), 1, own_level)
        self.assertIn("exit 1", commands(check)[commands(check).index(refusal[0]):])

    def test_a_binary_that_needs_a_newer_glibc_is_refused(self):
        text = BUILD.read_text()
        for newest in ("2.2.5", "2.3", "2.17", "2.27", "2.28"):
            with self.subTest(newest=newest):
                self.assertTrue(within_floor(text, newest))
        # 2.29 to 2.39: what a native build on Ubuntu 20.04 to 24.04 needs. 2.100 sorts after 2.28 as a version.
        for newest in ("2.29", "2.34", "2.36", "2.39", "2.100", "3.0"):
            with self.subTest(newest=newest):
                self.assertFalse(within_floor(text, newest))
        # No version read from the binary is not a pass.
        self.assertFalse(within_floor(text, ""))

    def test_the_release_doc_names_the_same_glibc(self):
        rows = [line for line in DOCS.read_text().splitlines() if line.lstrip().startswith("| `linux-")]
        self.assertEqual(len(rows), 2, rows)
        for row in rows:
            with self.subTest(row=row):
                self.assertIn("cargo-zigbuild", row)
                self.assertIn("glibc %s" % FLOOR, row)
                self.assertNotIn("native", row)
        self.assertNotIn("2.39", "\n".join(rows))


class DarwinBuild(unittest.TestCase):
    def test_the_darwin_link_writes_no_debug_map(self):
        # rustc links the C objects of ring and jemalloc from a temporary directory named anew each build; ld64.lld puts
        # their paths in the debug map and hashes the file into LC_UUID, which rustc's strip keeps. Without -S two builds
        # of one commit differ in the UUID and the code signature, and a release held to its dry run's binaries fails.
        wrappers = [line for line in commands(BUILD.read_text()).splitlines() if "exec clang --target=" in line]
        self.assertEqual(len(wrappers), 1, wrappers)
        self.assertIn("-fuse-ld=lld -Wl,-S ", wrappers[0])
        self.assertIn('"CARGO_TARGET_${upper}_LINKER=$tools/darwin-cc"', BUILD.read_text())


class WindowsBuild(unittest.TestCase):
    def test_the_windows_link_makes_no_pdb_and_is_reproducible(self):
        """Two builds of one commit differed in the Windows binary until the link got both flags (2026-12-07): without
        /Brepro the linker writes a new id at every link; with /Brepro and a PDB the id is a hash of the PDB, which
        differs too. /DEBUG:NONE must come after rustc's own /DEBUG, so it is a link-arg, and before the build."""
        lines = commands(BUILD.read_text()).splitlines()
        flags = [n for n, line in enumerate(lines) if "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS=" in line]
        build = [n for n, line in enumerate(lines) if line.strip().startswith("cargo xwin build ")]
        self.assertEqual((len(flags), len(build)), (1, 1))
        self.assertLess(flags[0], build[0])
        self.assertTrue(lines[flags[0]].strip().startswith("export "))
        self.assertIn("-C link-arg=/DEBUG:NONE -C link-arg=/Brepro", lines[flags[0]])


PAYLOAD = bytes(range(256)) * 4096


class Source(http.server.BaseHTTPRequestHandler):
    """One download source by path: /good, /wrong (another file of the same size), /missing, /cut (ends in the middle),
    /stalls (sends a piece and then nothing). Continues where the client says, as the real ones do."""
    protocol_version = "HTTP/1.0"

    def log_message(self, *_):
        pass

    def do_GET(self):
        kind = self.path.strip("/").split("?")[0]
        begin = int(re.fullmatch(r"bytes=(\d+)-", self.headers.get("Range") or "bytes=0-").group(1))
        self.server.asked.append((kind, begin))
        if kind == "missing":
            return self.send_error(404)
        body = (PAYLOAD if kind != "wrong" else PAYLOAD[::-1])[begin:]
        self.send_response(206 if begin else 200)
        self.send_header("Content-Length", str(len(body)))
        if begin:
            self.send_header("Content-Range", "bytes %d-%d/%d" % (begin, len(PAYLOAD) - 1, len(PAYLOAD)))
        self.end_headers()
        self.wfile.write(body if kind in ("good", "wrong") else body[:len(PAYLOAD) // 4])
        if kind == "stalls":
            self.wfile.flush()
            self.server.over.wait(20)


class Downloads(unittest.TestCase):
    """ziglang.org was slow on 2026-12-23: every try was cut off after five minutes and began at zero, and no release
    could be built. A tool comes from the first source that delivers the pinned file."""

    def setUp(self):
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Source)
        self.server.asked, self.server.over = [], threading.Event()
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.addCleanup(self.server.over.set)

    def fetch(self, *kinds):
        """fetch() of build.sh over these sources: (exit code, what the file holds or None)."""
        text = BUILD.read_text()
        function = re.search(r"^fetch\(\) \{\n.*?^\}$", text, re.S | re.M).group(0)
        urls = ["http://127.0.0.1:%d/%s" % (self.server.server_port, kind) for kind in kinds]
        with tempfile.TemporaryDirectory() as folder:
            file = Path(folder) / "tool"
            script = ("set -euo pipefail\nFETCH_MIN_SPEED=500000 FETCH_SLOW_AFTER=1\nlog() { :; }\nsleep() { :; }\n%s\n"
                      'fetch "$1" "$2" "$3" "${@:4}"' % function)
            done = subprocess.run(["bash", "-c", script, "bash", urls[0], hashlib.sha256(PAYLOAD).hexdigest(), str(file), *urls[1:]],
                                  capture_output=True, timeout=60)
            return done.returncode, file.read_bytes() if file.exists() else None

    def test_the_first_good_source_is_enough(self):
        self.assertEqual(self.fetch("good", "missing"), (0, PAYLOAD))
        self.assertEqual(self.server.asked, [("good", 0)])

    def test_a_slow_source_is_left_and_its_piece_is_continued_by_the_next(self):
        started = time.monotonic()
        self.assertEqual(self.fetch("stalls", "good"), (0, PAYLOAD))
        self.assertLess(time.monotonic() - started, 15)
        self.assertEqual(self.server.asked, [("stalls", 0), ("good", len(PAYLOAD) // 4)])

    def test_a_cut_off_download_goes_on_where_it_stopped(self):
        self.assertEqual(self.fetch("cut"), (1, PAYLOAD[:len(PAYLOAD) * 3 // 4]))
        self.assertEqual([begin for _, begin in self.server.asked], [0, len(PAYLOAD) // 4, len(PAYLOAD) // 2])
        self.server.asked.clear()
        self.assertEqual(self.fetch("cut", "good"), (0, PAYLOAD))

    def test_a_wrong_file_is_never_taken_and_nothing_of_it_is_kept(self):
        self.assertEqual(self.fetch("wrong"), (1, None))
        self.server.asked.clear()
        self.assertEqual(self.fetch("wrong", "good"), (0, PAYLOAD))
        self.assertEqual(self.server.asked, [("wrong", 0), ("good", 0)])

    def test_a_missing_file_is_passed_over(self):
        self.assertEqual(self.fetch("missing", "good"), (0, PAYLOAD))
        self.assertEqual(self.fetch("missing"), (1, None))

    def test_zig_comes_from_a_mirror_first_and_from_its_own_site_last(self):
        text = BUILD.read_text()
        zig = re.search(r"^fetch_zig\(\) \{\n.*?^\}$", text, re.S | re.M).group(0)
        sources = re.findall(r'"(https://[^"]+)"', zig)
        self.assertGreater(len(sources), 3)
        self.assertTrue(sources[-1].startswith("https://ziglang.org/"))
        self.assertFalse(any(source.startswith("https://ziglang.org/") for source in sources[:-1]))
        self.assertEqual(text.count("https://ziglang.org/download/$ZIG_VERSION/"), 1)
        self.assertEqual(text.count('fetch_zig "$ZIG_SHA256" "$tools/zig.tar.xz"'), 2)


if __name__ == "__main__":
    unittest.main()
