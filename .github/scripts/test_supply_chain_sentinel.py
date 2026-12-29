"""Tests for the capability gate and its exception list."""

from __future__ import annotations

import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path

import supply_chain_sentinel as sentinel

REASON = "The test writes a temporary folder and removes it."
NET = "use std::net::TcpStream;"
FS = "use std::fs;"


class CapDiff(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        for side in ("old", "new"):
            self.write(side, "src/a.rs", FS)

    def write(self, side: str, name: str, text: str) -> None:
        p = self.base / side / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def run_gate(self, exceptions: object = None) -> tuple[int, dict, str]:
        listing = self.base / "exceptions.json"
        if not isinstance(exceptions, str):
            exceptions = json.dumps({"schema": sentinel.EXCEPTIONS_SCHEMA, "exceptions": exceptions or []})
        listing.write_text(exceptions)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = sentinel.cmd_cap_diff(str(self.base / "old"), str(self.base / "new"), [], str(listing))
        return code, json.loads(out.getvalue()), err.getvalue()

    @staticmethod
    def entry(path: str = "tests/b.rs", caps: tuple[str, ...] = ("rust_fs",), reason: str = REASON) -> dict:
        return {"path": path, "capabilities": list(caps), "reason": reason}

    def test_no_change_passes(self) -> None:
        self.assertEqual(self.run_gate()[0], 0)

    def test_a_new_file_with_a_capability_fails(self) -> None:
        self.write("new", "tests/b.rs", FS)
        code, out, _ = self.run_gate()
        self.assertEqual((code, out["expanded_capabilities"]), (1, {"rust_fs": ["tests/b.rs"]}))

    def test_a_listed_file_passes_and_is_announced(self) -> None:
        self.write("new", "tests/b.rs", FS)
        code, out, err = self.run_gate([self.entry()])
        self.assertEqual((code, out["excepted"][0]["path"]), (0, "tests/b.rs"))
        self.assertIn("::warning", err)
        self.assertIn(REASON, err)

    def test_an_exception_covers_only_its_own_capability(self) -> None:
        self.write("new", "tests/b.rs", FS + NET)
        code, out, _ = self.run_gate([self.entry()])
        self.assertEqual((code, out["added_capabilities"], list(out["expanded_capabilities"])), (1, ["rust_net"], ["rust_net"]))

    def test_an_exception_covers_only_its_own_file(self) -> None:
        self.write("new", "tests/b.rs", FS)
        self.write("new", "src/c.rs", FS)
        code, out, _ = self.run_gate([self.entry()])
        self.assertEqual((code, out["expanded_capabilities"]), (1, {"rust_fs": ["src/c.rs"]}))

    def test_a_capability_new_to_the_repo_can_be_listed(self) -> None:
        self.write("new", "tests/b.rs", NET)
        self.assertEqual(self.run_gate([self.entry(caps=("rust_net",))])[0], 0)

    def test_bad_lists_fail_even_when_nothing_changed(self) -> None:
        good = self.entry("src/a.rs")
        self.assertEqual(self.run_gate([good])[0], 0)
        bad: list[object] = [
            [self.entry("src/gone.rs")],
            [self.entry("src/*.rs")],
            [self.entry("src/a.rs", ("rust_net",))],
            [self.entry("src/a.rs", ("made_up",))],
            [self.entry("src/a.rs", ())],
            [self.entry("src/a.rs", reason="ok")],
            [self.entry("src/a.rs", reason=REASON + "\n::error::x")],
            [good, good],
            [{**good, "note": "x"}],
            [{"path": "src/a.rs", "capabilities": ["rust_fs"]}],
            [{**good, "path": ["src/a.rs"]}],
            [{**good, "capabilities": [["rust_fs"]]}],
            ["src/a.rs"],
            "not json",
            "[]",
            '{"schema": "other", "exceptions": []}',
        ]
        for case in bad:
            with self.subTest(case=case):
                code, out, _ = self.run_gate(case)
                self.assertEqual(code, 1)
                self.assertTrue(out["exception_problems"])

    def test_a_missing_list_fails(self) -> None:
        with contextlib.redirect_stdout(io.StringIO()):
            code = sentinel.cmd_cap_diff(str(self.base / "old"), str(self.base / "new"), [], str(self.base / "none.json"))
        self.assertEqual(code, 1)


if __name__ == "__main__":
    unittest.main()
