#!/usr/bin/env python3

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest


SCRIPT = Path(__file__).with_name("public_boundary.py")
SPEC = importlib.util.spec_from_file_location("public_boundary", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
boundary = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(boundary)
REPOSITORY_ROOT = Path(__file__).resolve().parents[2]


class PublicBoundaryTest(unittest.TestCase):
    def test_private_recording_references_are_rejected(self) -> None:
        cases = (
            ("source.rs", "/// Film 42: an edit waits for upload."),
            ("tests/example.rs", 'assert!(ok, "see take r42");'),
            ("test/example.txt", "One session spent 42 seconds waiting."),
            ("fixture.md", "Sessions with these rules used 42 tokens."),
            ("wrapped.rs", "/// A recorded\n/// session took too long."),
            ("fixture.txt", "search scorecard"),
            ("fixture.jsonl", '{"note": "In recorded sessions this happened."}'),
            ("CHANGELOG.md", "- A recorded session made 42 tool calls."),
        )
        for filename, contents in cases:
            with self.subTest(filename=filename), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                path = root / filename
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(contents, encoding="utf-8")
                with self.assertRaisesRegex(boundary.BoundaryError, "private recording"):
                    boundary.verify_paths_and_source(root)

    def test_product_film_wording_is_allowed(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            path = root / "crates/mcp-tools/src/domains/studio/words.rs"
            path.parent.mkdir(parents=True)
            product_copy = "Make a film. Cutting the recorded sessions into the film."
            path.write_text(product_copy, encoding="utf-8")
            boundary.verify_paths_and_source(root)
            path.write_text(product_copy + " See take r42.", encoding="utf-8")
            with self.assertRaisesRegex(boundary.BoundaryError, "private recording"):
                boundary.verify_paths_and_source(root)

    def test_private_search_names_are_rejected_in_public_comments_and_copy(self) -> None:
        for name in ("Voyage", "neo4j", "QDRANT"):
            with tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                (root / "public.rs").write_text(f'// Service uses {name}\n', encoding="utf-8")
                with self.assertRaisesRegex(boundary.BoundaryError, "private search/storage"):
                    boundary.verify_paths_and_source(root)

    def test_internal_review_labels_are_rejected(self) -> None:
        for label in ("Review MUST 2(c)", "Review SHOULD 4", "Review NIT 8", "Review 2, nit 3"):
            with tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                (root / "public.rs").write_text(f"/// {label}: what the test checks.\n", encoding="utf-8")
                with self.assertRaisesRegex(boundary.BoundaryError, "internal review label"):
                    boundary.verify_paths_and_source(root)
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "public.md").write_text(
                "A review should 2 times out of 3 find it; reviewers must 1 by 1 agree.\n", encoding="utf-8"
            )
            (root / "public.rs").write_text("// Review the 3 nits before a release.\n", encoding="utf-8")
            boundary.verify_paths_and_source(root)

    def test_repository_satisfies_public_boundary(self) -> None:
        # The release version, from the manifest, so a version bump never has to edit this test.
        expected = json.loads((REPOSITORY_ROOT / "package.json").read_text(encoding="utf-8"))["version"]
        self.assertEqual(boundary.verify(REPOSITORY_ROOT), expected)

    def test_forbidden_private_source_is_detected(self) -> None:
        with tempfile.TemporaryDirectory(prefix="public-boundary-") as temporary:
            root = Path(temporary)
            source = root / "leak.rs"
            source.write_text('const URI: &str = "MONGODB_ATLAS_URI";\n', encoding="utf-8")
            with self.assertRaisesRegex(boundary.BoundaryError, "private operator connection"):
                boundary.verify_paths_and_source(root)

    def test_excluded_directory_is_detected(self) -> None:
        with tempfile.TemporaryDirectory(prefix="public-boundary-") as temporary:
            root = Path(temporary)
            (root / "deploy").mkdir()
            with self.assertRaisesRegex(boundary.BoundaryError, "Excluded top-level"):
                boundary.verify_paths_and_source(root)

    def test_developer_checkout_and_private_fixture_are_detected(self) -> None:
        with tempfile.TemporaryDirectory(prefix="public-boundary-") as temporary:
            root = Path(temporary)
            source = root / "leak.rs"
            source.write_text(
                'const PATH: &str = "/home/developer/dev/maker/contextadmin";\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(boundary.BoundaryError, "developer checkout layout"):
                boundary.verify_paths_and_source(root)

    def test_private_identifier_in_documentation_is_detected(self) -> None:
        with tempfile.TemporaryDirectory(prefix="public-boundary-") as temporary:
            root = Path(temporary)
            source = root / "architecture.md"
            source.write_text(
                "Clone github.com/contextstream/contextadmin for the backend.\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(boundary.BoundaryError, "private repository fixture"):
                boundary.verify_paths_and_source(root)

    def test_unknown_uuid_literal_is_detected(self) -> None:
        with tempfile.TemporaryDirectory(prefix="public-boundary-") as temporary:
            root = Path(temporary)
            source = root / "leak.rs"
            source.write_text(
                'const ID: &str = "123e4567-e89b-42d3-a456-426614174000";\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(boundary.BoundaryError, "non-documentation UUID"):
                boundary.verify_paths_and_source(root)


if __name__ == "__main__":
    unittest.main()
