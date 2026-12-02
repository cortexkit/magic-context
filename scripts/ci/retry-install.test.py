#!/usr/bin/env python3
"""Exercise bounded installs with local stub commands, not a package registry."""

from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest


HELPER = Path(__file__).with_name("retry-install.py")
STUB = """
from pathlib import Path
import subprocess
import sys
import time

attempts = Path('count')
count = int(attempts.read_text()) + 1 if attempts.exists() else 1
attempts.write_text(str(count))
mode = sys.argv[1]
if mode == 'stall' or (mode == 'stall-once' and count == 1):
    time.sleep(60)
if mode == 'fail-twice' and count < 3:
    sys.exit(9)
if mode == 'dirty':
    partial = Path('partial')
    if count == 1:
        partial.mkdir()
        subprocess.Popen([sys.executable, '-c', "import time; time.sleep(0.65); open('orphan', 'w').close()"])
        time.sleep(60)
    assert not partial.exists(), 'the previous attempt left a partial tree'
"""


class RetryInstallTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def run_stub(self, mode, *options):
        return subprocess.run(
            [sys.executable, str(HELPER.resolve()), "--label", "stub install", "--timeout", "0.4",
             "--delay", "0.02", *options, "--", sys.executable, "-c", STUB, mode],
            cwd=self.root, capture_output=True, text=True, timeout=8,
        )

    def check_attempts(self, result, count):
        self.assertEqual((self.root / "count").read_text(), str(count))
        self.assertEqual(result.stderr.count("; retrying"), count - 1, result.stderr)

    def test_timeout_then_success(self):
        result = self.run_stub("stall-once")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 2)
        self.assertIn("attempt 1/3 failed (timeout after 0.4s); retrying", result.stderr)

    def test_exit_errors_then_success(self):
        result = self.run_stub("fail-twice")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 3)
        for number in (1, 2):
            self.assertIn(f"attempt {number}/3 failed (exit code 9); retrying", result.stderr)

    def test_always_stalling_fails_after_three_attempts(self):
        start = time.monotonic()
        result = self.run_stub("stall")
        self.assertLess(time.monotonic() - start, 6)
        self.assertEqual(result.returncode, 124, result.stderr)
        self.check_attempts(result, 3)
        self.assertIn("stub install failed after 3 attempts (timeout after 0.4s)", result.stderr)

    def test_success_runs_once(self):
        result = self.run_stub("success")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 1)

    def test_timeout_stops_children_and_cleans_scratch(self):
        result = self.run_stub("dirty", "--reset", "partial")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.check_attempts(result, 2)
        # If the helper killed only the parent, the child could still write.
        time.sleep(0.7)
        self.assertFalse((self.root / "orphan").exists())


if __name__ == "__main__":
    unittest.main()
