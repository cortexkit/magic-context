#!/usr/bin/env python3
"""Test the tracked-file agent ID guard in a temporary repository."""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent


class AgentIdChecks(unittest.TestCase):
    def test_tracked_files_and_allowlist(self):
        (ROOT / "target/scratch").mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=ROOT / "target/scratch") as directory:
            root = Path(directory)
            (root / "scripts").mkdir()
            shutil.copyfile(ROOT / "scripts/check-agent-ids.py", root / "scripts/check-agent-ids.py")
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            # Construct disallowed examples so this test itself remains safe to ship.
            bad = "agent_" + "abcdef1234567890"
            (root / "tracked.txt").write_text("agent_0123456789abcdef\nagent_00000000abcdef12\n" + bad + "\n")
            (root / "untracked.txt").write_text(bad)
            subprocess.run(["git", "add", "tracked.txt"], cwd=root, check=True)
            command = ["python3", "scripts/check-agent-ids.py"]
            result = subprocess.run(command, cwd=root, text=True, capture_output=True)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("tracked.txt:3:", result.stderr)
            self.assertNotIn("untracked.txt", result.stderr)
            (root / "tracked.txt").write_text("agent_0123456789abcdef\nagent_00000000abcdef12\n")
            result = subprocess.run(command, cwd=root, text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
