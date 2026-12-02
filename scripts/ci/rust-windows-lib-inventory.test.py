#!/usr/bin/env python3
"""Exercise the archive proof without needing a Windows test executable."""

import json
from pathlib import Path
import runpy
import tempfile
import unittest
import xml.etree.ElementTree as ET


check = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-inventory.py")))["check"]
timings = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-measure.py")))["timings"]
rows = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-summary.py")))["rows"]


class InventoryTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        self.names = {"a": False, "b": False, "probe": True}
        self.write("cargo-list.txt", "b: test\nprobe: test\na: test\n")
        self.write("cargo-ignored.txt", "probe: test\n")
        self.write_selection("all", set(self.names))

    def write(self, name, text):
        (self.directory / name).write_text(text, encoding="utf-8")

    def write_selection(self, name, selected):
        self.write(name + ".json", json.dumps({"rust-suites": {"mc-module": {
            "status": "listed", "testcases": {
                test: {"ignored": ignored, "filter-match": {"status": "matches" if test in selected else "mismatch"}}
                for test, ignored in self.names.items()
            },
        }}}))

    def test_exact_disjoint_inventory_preserves_ignored_names(self):
        self.write_selection("lib-1", {"a", "probe"})
        self.write_selection("lib-2", {"b"})
        check(self.directory, 2)
        self.assertEqual((self.directory / "lib-1-names.txt").read_text(), "a\nprobe\n")
        self.assertEqual((self.directory / "lib-2-names.txt").read_text(), "b\n")

    def test_duplicate_or_missing_test_rejects_archive(self):
        self.write_selection("lib-1", {"a", "probe"})
        for selected in ({"a", "b"}, {"a"}):
            with self.subTest(selected=selected):
                self.write_selection("lib-2", selected)
                with self.assertRaisesRegex(ValueError, "missing, duplicated or changed"):
                    check(self.directory, 2)

    def test_ignored_policy_must_match_cargo(self):
        self.write("cargo-ignored.txt", "b: test\n")
        with self.assertRaisesRegex(ValueError, "ignored-test policy differs"):
            check(self.directory, 2)


class MeasurementTests(unittest.TestCase):
    def test_partial_log_names_timeouts_and_inflight_tests_without_junit(self):
        log = """       START [         ] mc-module (1/3) passed
        PASS [   0.020s] mc-module passed
       START [         ] mc-module (2/3) timed_out
     TIMEOUT [ 600.011s] mc-module timed_out
       START [         ] mc-module (3/3) slow
        SLOW [> 60.000s] mc-module slow
"""
        self.assertEqual(timings(log, None, {"passed", "timed_out", "slow"}), [
            ("timed_out", 600.011, "TIMEOUT"), ("passed", 0.02, "PASS"), ("slow", None, "running at cutoff"),
        ])

    def test_junit_supplies_failure_without_text_log(self):
        report = ET.fromstring('<testsuite><testcase name="panic" time="1.25"><failure/></testcase></testsuite>')
        self.assertEqual(timings("", report, {"panic"}), [("panic", 1.25, "FAIL")])

    def test_summary_distinguishes_archive_failure_from_part_failure(self):
        key = "Windows x86_64-pc-windows-msvc default lib"
        job = {"conclusion": "failure", "steps": [{"name": "Run lib partition", "conclusion": "skipped"}]}
        self.assertEqual(next(rows({f"Rust ({key} part 1)": job}, 1))[-1], "archive not built")
        job["steps"][0]["conclusion"] = "failure"
        producer = {"steps": [{"name": "Publish lib archive", "conclusion": "success"}]}
        self.assertEqual(next(rows({f"Rust ({key} archive)": producer, f"Rust ({key} part 1)": job}, 1))[-1], "failure")


if __name__ == "__main__":
    unittest.main(verbosity=2)
