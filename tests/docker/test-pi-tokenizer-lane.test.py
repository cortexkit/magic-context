#!/usr/bin/env python3
"""Exercise the tokenizer smoke check without starting Pi or Oh My Pi."""

from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
DOCKER = ROOT / "tests/docker"
CHECK = DOCKER / "check-pi-tokenizer.sh"
LOADER = ROOT / "packages/plugin/src/hooks/magic-context/read-session-formatting.ts"


class PiTokenizerLaneTests(unittest.TestCase):
    def test_both_lanes_check_the_plugin_log_after_the_mock_request(self):
        for host in ("pi", "omp"):
            with self.subTest(host=host):
                lane = (DOCKER / f"test-{host}-e2e.sh").read_text()
                self.assertIn(f'source "$(dirname -- "${{BASH_SOURCE[0]}}")/{CHECK.name}"', lane)
                request = lane.index(f"timeout --signal=KILL 60 {host} --print")
                self.assertIn("'check_pi_tokenizer \"$PLUGIN_LOG\"'", lane[request:])

    def test_clean_log_passes_and_warning_or_missing_log_fails(self):
        warning = re.search(r'ai-tokenizer[^"\n]*?;', LOADER.read_text().split("function warnTokenizerFallback", 1)[1])
        self.assertIsNotNone(warning, "Update the smoke check if the tokenizer warning changes")
        with tempfile.TemporaryDirectory(prefix="mc-pi-tokenizer-") as temp:
            log = Path(temp) / "plugin with spaces.log"

            def check():
                return subprocess.run(
                    ["bash", "-c", 'source "$1"; check_pi_tokenizer "$2"', "bash", str(CHECK), str(log)],
                    text=True, capture_output=True, check=False,
                )

            result = check()
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn(f"plugin log not found at {log}", result.stderr)
            log.write_text("[magic-context] plugin loaded\n")
            result = check()
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            log.write_text(f"[timestamp] [magic-context] {warning[0]} using approximate token counts\n")
            result = check()
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn(warning[0], result.stderr)


if __name__ == "__main__":
    unittest.main()
