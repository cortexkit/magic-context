#!/usr/bin/env python3
"""Exercise the home path name guard on synthetic tracked files without touching the real index."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent


BAD = "jdoe"
REAL = "realperson"


class HomePathNameChecks(unittest.TestCase):
    def setUp(self):
        (ROOT / "target/scratch").mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(dir=ROOT / "target/scratch")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "scripts").mkdir()
        shutil.copyfile(
            ROOT / "scripts/check-home-path-names.py",
            self.root / "scripts/check-home-path-names.py",
        )
        self.git("init", "-q")
        self.bin = self.root / "bin"
        self.bin.mkdir()

    def git(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["git", *args],
            cwd=self.root,
            check=True,
            capture_output=True,
            text=True,
        )

    def write(self, rel: str, content, track: bool = True) -> None:
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, bytes):
            path.write_bytes(content)
        else:
            path.write_text(content, encoding="utf-8")
        if track:
            self.git("add", "--", rel)

    def run_check(self, extra_env: dict | None = None) -> subprocess.CompletedProcess:
        env = dict(os.environ)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["python3", str(self.root / "scripts/check-home-path-names.py")],
            cwd=self.root,
            env=env,
            text=True,
            capture_output=True,
            check=False,
        )

    def test_allowlisted_names_placeholders_and_dot_directories_pass(self):
        self.write(
            "src/fixtures.txt",
            "\n".join(
                [
                    "/Users/example/a /home/alice/b /Users/anna /home/runner/x",
                    "/Users/user/a /Users/runner /home/user/work C:/Users/dev/app",
                    'r"C:\\Users\\example\\work" C:\\Users\\alice\\app',
                    "C:/Users/user/doc C:/Users/alice/a",
                    "/Users/<USER>/proj C:\\Users\\<user>\\.cache",
                    "$SNAPSHOT/home/.local/share/opencode",
                ]
            ),
        )
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("tracked text files checked", result.stdout)

    def test_reports_every_violation_with_file_line_and_replacement(self):
        self.write(
            "src/a.ts",
            f'const ok = "/Users/example/app";\nexport const p = "/Users/{BAD}/work";\n',
        )
        self.write(
            "scripts/b.py",
            f"one = '/home/{REAL}/work'\n"
            "ok = '/home/user/keep'\n"
            f'two = r"C:\\Users\\{BAD}\\AppData"\n'
            f'three = "C:/Users/{BAD}/docs and /home/{BAD} too"\n',
        )
        result = self.run_check()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("src/a.ts:2:", result.stderr)
        self.assertIn(f"found '/Users/{BAD}'", result.stderr)
        self.assertIn("write '/Users/example' instead", result.stderr)
        self.assertIn("scripts/b.py:1:", result.stderr)
        self.assertIn("write '/home/example' instead", result.stderr)
        self.assertIn("scripts/b.py:3:", result.stderr)
        self.assertIn("write 'C:\\Users\\example' instead", result.stderr)
        self.assertIn("scripts/b.py:4:", result.stderr)
        self.assertIn("write 'C:/Users/example' instead", result.stderr)
        # Both bad segments on line 4 are reported, and C:/Users/ is reported once.
        line_four = [
            line for line in result.stderr.splitlines()
            if line.strip().startswith("scripts/b.py:4:")
        ]
        self.assertEqual(len(line_four), 2, result.stderr)
        self.assertNotIn("src/a.ts:1:", result.stderr)

    def test_lowercase_drive_and_long_path_prefix_are_checked(self):
        self.write("src/win.txt", f"c:\\users\\{BAD}\\a\n\\\\?\\C:\\Users\\{BAD}\\b\n")
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("src/win.txt:1:", result.stderr)
        self.assertIn("src/win.txt:2:", result.stderr)

    def test_untracked_and_binary_files_are_skipped(self):
        self.write("notes/untracked.txt", f"/Users/{BAD}/private", track=False)
        self.write("assets/data.bin", b"\x00\xff/Users/" + BAD.encode() + b"/private\x00\xfe", track=True)
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 binary files skipped", result.stdout)

    def test_fails_closed_when_git_listing_fails(self):
        fake_git = self.bin / "git"
        fake_git.write_text("#!/bin/sh\necho simulated git failure >&2\nexit 1\n")
        fake_git.chmod(0o755)
        result = self.run_check({"PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}"})
        self.assertEqual(result.returncode, 2)
        self.assertIn("BLIND: home path check could not run", result.stderr)


if __name__ == "__main__":
    unittest.main()
