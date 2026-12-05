#!/usr/bin/env python3
"""Exercise the timing patterns and ratchet without starting a timer."""

import json
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parent.parent
SCRIPT = "scripts/check-test-timing.py"
GUARD = runpy.run_path(str(ROOT / SCRIPT))
ELAPSED = "const started = performance.now();\nexpect(performance.now() - started).toBeLessThan(50);\n"


class TimingPatterns(unittest.TestCase):
    def assert_matches(self, source, expected, *, python=False):
        hits, errors = GUARD["scan"](source, python=python)
        self.assertEqual(errors, [])
        self.assertEqual([(hit.line, hit.kind) for hit in hits], expected)

    def test_elapsed_bound_tracks_clock_values_and_wrapped_assertions(self):
        cases = [
            (ELAPSED, 2),
            ("const t = Date.now();\nconst cost = Date.now() - t;\nexpect(cost < 50).toBe(true);", 3),
            ("const t = process.hrtime();\nconst elapsed = process.hrtime(t);\nassert(elapsed[0] > 1);", 3),
            ("const t = Bun.nanoseconds();\nconst diff = Bun.nanoseconds() - t;\n"
             "expect(\n    diff,\n).toBeGreaterThanOrEqual(50);", 3),
            ("const t = process.hrtime.bigint();\nconst t2 = process.hrtime.bigint();\n"
             "expect(t2 - t).toBeLessThanOrEqual(1n);", 3),
        ]
        for source, line in cases:
            with self.subTest(source=source):
                self.assert_matches(source, [(line, "elapsed-bound")])

    def test_fixed_sleep_followed_by_positive_assertion(self):
        cases = [
            ("await sleep(50);\nexpect(complete()).toBe(true);", 1),
            ("await Bun.sleep(delayMs);\nexpect(complete()).toBe(true);", 1),
            ("await new Promise(r => setTimeout(r, 50));\nexpect(complete()).toBe(true);", 1),
            ("await new Promise<void>(\n  (resolve) => setTimeout(resolve, 50),\n);\n"
             "expect(complete()).toBe(true);", 1),
            ('import { setTimeout as pause } from "node:timers/promises";\n'
             "await pause(50);\nexpect(complete()).toBe(true);", 2),
            ("const pause = promisify(setTimeout);\nawait pause(50);\nexpect(complete()).toBe(true);", 2),
        ]
        for source, line in cases:
            with self.subTest(source=source):
                self.assert_matches(source, [(line, "sleep-before-assert")])

    def test_fixed_wait_is_used_as_negative_evidence(self):
        self.assert_matches("await Bun.sleep(50);\nexpect(observed).not.toHaveBeenCalled();", [(1, "timed-negative")])
        self.assert_matches(
            'const winner = await Promise.race([event, Bun.sleep(50).then(() => "absent")]);\n'
            'expect(winner).toBe("absent");',
            [(1, "timed-negative")],
        )

    def test_python_clocks_and_sleep(self):
        self.assert_matches(
            "start = time.monotonic()\nelapsed = time.monotonic() - start\nself.assertLess(elapsed, 1)\n"
            "time.sleep(0.1)\nassert not calls\nassert not event.wait(timeout=0.25)",
            [(3, "elapsed-bound"), (4, "timed-negative"), (6, "timed-negative")],
            python=True,
        )

    def test_allowed_watchdog_controlled_clock_and_logged_duration(self):
        cases = [
            "await waitFor(() => appeared, { timeout: 10_000 });\nexpect(appeared).toBe(true);",
            "const clock = fakeClock();\nconst start = clock.now();\nawait clock.advance(250);\n"
            "expect(clock.now() - start).toBeLessThan(500);",
            "const start = performance.now();\nconst elapsed = performance.now() - start;\n"
            "console.log(elapsed);\nexpect(rows.length).toBeLessThan(50);",
            "await new Promise(r => setTimeout(r, 0));\nexpect(complete()).toBe(true);",
            "while (!appeared && Date.now() < deadline) await Bun.sleep(25);\nexpect(appeared).toBe(true);",
            "await Bun.sleep(50);\nawait waitFor(() => appeared, { timeout: 10_000 });\nexpect(appeared).toBe(true);",
            "expect(appeared).toBe(true); await Bun.sleep(50);",
            "await Promise.race([event, new Promise((_, reject) => setTimeout(reject, 50))]);\n"
            "expect(duplicates).toHaveLength(0);",
            "await Bun.sleep(50);\ntest('another case', () => {\n  expect(appeared).toBe(true);\n});",
        ]
        for source in cases:
            with self.subTest(source=source):
                self.assert_matches(source, [])

    def test_comments_and_obvious_literals_do_not_match(self):
        self.assert_matches(
            "// await Bun.sleep(50);\n/*\nexpect(Date.now() - started).toBeLessThan(50);\n*/\n"
            'const example = "await Bun.sleep(50);";\nconst longer = `sample \\`\n'
            "expect(performance.now() - started).toBeLessThan(50);`;\n"
            "expect(ready).toBe(true); // await Bun.sleep(50);",
            [],
        )
        self.assert_matches("# time.sleep(2)\nexample = '''\ntime.sleep(2)\n'''\nassert ready", [], python=True)

    def test_trailing_exemption_requires_a_reason_and_preserves_surrounding_lines(self):
        self.assert_matches(
            ELAPSED.rstrip() + " // timing-ok: The harness swaps in a controlled clock.\n" + ELAPSED,
            [(4, "elapsed-bound")],
        )
        self.assert_matches("time.sleep(1) # timing-ok: The subprocess controls this clock.\nassert ready", [], python=True)
        for source, python in [(ELAPSED.rstrip() + " // timing-ok:   ", False), ("time.sleep(1) # timing-ok:", True)]:
            with self.subTest(python=python):
                _, errors = GUARD["scan"](source, python=python)
                self.assertEqual(errors, [len(source.splitlines())])
        self.assert_matches(ELAPSED.rstrip() + ' // see "timing-ok: not a directive"', [(2, "elapsed-bound")])


class RustTimingPatterns(unittest.TestCase):
    def assert_rust(self, body, expected, *, attr="#[tokio::test]", imports=""):
        source = f"{imports}\n{attr}\nasync fn example() {{\n{body}\n}}\n"
        hits, errors = GUARD["scan_rust"](source)
        self.assertEqual(errors, [])
        self.assertEqual([(hit.line - 3, hit.kind) for hit in hits], expected)

    def test_rust_elapsed_bounds(self):
        for body in (
            "let started = Instant::now();\nassert!(started.elapsed() < Duration::from_secs(2));",
            "let started = SystemTime::now();\nassert!(SystemTime::now().duration_since(started).unwrap() < budget);",
            "let started = Instant::now();\nassert!(Instant::now() - started < budget);",
            "let started = Instant::now();\nlet cost = started.elapsed();\nassert_eq!(cost, cap);",
        ):
            with self.subTest(body=body):
                self.assert_rust(body, [(body.count("\n") + 1, "elapsed-bound")])

    def test_rust_elapsed_logging_and_clock_fixtures_are_not_bounds(self):
        self.assert_rust("let started = Instant::now();\nlet cost = started.elapsed();\n"
                         'assert!(rows < 10, "took {cost:?}");\nassert_eq!(count(cost), 2);', [])
        self.assert_rust("let start = Instant::now();\nassert_eq!(ready_at(start + budget - slack), false);", [])
        self.assert_rust("let epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();\n"
                         "assert_eq!(render(epoch), expected);", [])

    def test_rust_sleep_before_assertion(self):
        for sleep, imports in (
            ("std::thread::sleep(delay);", ""),
            ("tokio::time::sleep(\n    delay,\n).await;", ""),
            ("sleep(delay).await;", "use tokio::time::{sleep, timeout};"),
        ):
            with self.subTest(sleep=sleep):
                self.assert_rust(sleep + "\nassert_eq!(count(), 0);", [(1, "sleep-before-assert")], imports=imports)

    def test_rust_sleep_without_a_later_assertion_or_with_a_readiness_signal(self):
        for body in (
            "assert!(ready());\nstd::thread::sleep(delay);",
            "while !ready() { tokio::time::sleep(delay).await; }\nassert!(ready());",
            "tokio::time::sleep(delay).await;\n" + "action();\n" * 8 + "assert!(ready());",
            "tokio::time::sleep(delay).await;\ntokio::time::timeout(limit, ready()).await.unwrap();\nassert!(got_it());",
        ):
            with self.subTest(body=body):
                self.assert_rust(body, [])

    def test_rust_timeout_expiry_is_the_result(self):
        for body in (
            "assert!(tokio::time::timeout(delay, ready()).await.is_err());",
            "assert!(matches!(rx.recv_timeout(delay), Err(_)));",
            "tokio::time::timeout(delay, ready()).await.unwrap_err();",
            "tokio::time::timeout(delay, std::future::pending::<()>()).await.unwrap_err();",
            "assert!(tokio::time::timeout(delay, ready()).await.ok().is_none());",
            "let result = tokio::time::timeout(delay, ready()).await;\nassert!(result.is_err());",
            "let early = tokio::time::timeout(delay, ready()).await.is_ok();\nassert!(!early);",
            "let error = rx.recv_timeout(delay).is_err();\nassert!(error);",
            'match rx.recv_timeout(delay) { Err(_) => (), Ok(_) => panic!("arrived early"), }',
        ):
            with self.subTest(body=body):
                self.assert_rust(body, [(1, "timed-negative")])

    def test_rust_watchdogs_and_inner_errors_do_not_match(self):
        for body in (
            'let got = tokio::time::timeout(limit, ready()).await.expect("ready");\nassert!(got.is_none());',
            "tokio::time::timeout(limit, fallible()).await.unwrap().unwrap_err();",
            "assert!(!tokio::time::timeout(limit, ready()).await.is_err());",
            "assert!(!matches!(rx.recv_timeout(delay), Err(_)));",
            "assert_eq!(rx.recv_timeout(limit).is_err(), false);",
            "let result = rx.recv_timeout(limit);\nassert!(!result.is_err());",
            "if let Err(_) = rx.recv_timeout(limit) { panic!() }",
            'match rx.recv_timeout(limit) { Ok(_) => (), Err(_) => panic!("never arrived"), }',
        ):
            with self.subTest(body=body):
                self.assert_rust(body, [])
        timer = "async fn timer() { tokio::time::timeout(limit, std::future::pending::<()>()).await.unwrap_err(); }"
        self.assertEqual(GUARD["scan_rust"](timer, whole_file=True), ([], []))

    def test_rust_paused_clock_is_local_and_can_resume(self):
        waits = ("let started = tokio::time::Instant::now();\n"
                 "tokio::time::sleep(delay).await;\nassert!(started.elapsed() < cap);\n"
                 "assert!(tokio::time::timeout(delay, ready()).await.is_err());")
        self.assert_rust(waits, [], attr="#[tokio::test(start_paused = true)]")
        self.assert_rust("tokio::time::pause();\n" + waits, [])
        self.assert_rust("tokio::time::resume();\n" + waits, [(3, "sleep-before-assert"), (4, "elapsed-bound"),
                         (5, "timed-negative")], attr="#[tokio::test(start_paused = true)]")
        self.assert_rust(waits + "\ntokio::time::pause();", [(2, "sleep-before-assert"), (3, "elapsed-bound"),
                         (4, "timed-negative")])
        self.assert_rust("let runtime = tokio::runtime::Builder::new_current_thread().start_paused(true).build().unwrap();\n"
                         "runtime.block_on(async {\n" + waits + "\n});", [])

    def test_rust_tokio_pause_does_not_control_os_clocks(self):
        self.assert_rust("let start = std::time::Instant::now();\nstd::thread::sleep(delay);\n"
                         "assert!(start.elapsed() >= delay);\nassert!(rx.recv_timeout(delay).is_err());",
                         [(2, "sleep-before-assert"), (3, "elapsed-bound"), (4, "timed-negative")],
                         attr="#[tokio::test(start_paused = true)]")

    def test_rust_literals_and_exemptions(self):
        self.assert_rust('let example = r#" } tokio::time::sleep(delay).await; assert!(ready()) "#;\n'
                         '/* /* nested comment */ std::thread::sleep(delay); */\n'
                         "let c = '}'; // std::thread::sleep(delay);\nassert!(ready());\n"
                         "std::thread::sleep(delay); // timing-ok: The fixture needs a native clock.\n"
                         "assert!(ready());", [])
        _, errors = GUARD["scan_rust"]("#[test] fn sample() { rx.recv_timeout(delay); // timing-ok:\n}")
        self.assertEqual(errors, [1])


class TimingRatchet(unittest.TestCase):
    path = "packages/plugin/src/new.test.tsx"

    def setUp(self):
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        temp = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "scripts").mkdir()
        shutil.copyfile(ROOT / SCRIPT, self.root / SCRIPT)
        subprocess.run(["git", "init", "-q"], cwd=self.root, check=True)

    def write(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")

    def check(self, entries):
        self.write(GUARD["ALLOWLIST"], json.dumps(entries))
        return subprocess.run(
            ["python3", str(self.root / SCRIPT)], cwd=self.root / "scripts",
            text=True, capture_output=True, check=False,
        )

    def allowed(self, count):
        return {self.path: {"elapsed-bound": count, "reason": "Fixture for exact-count validation."}}

    def test_exact_count_passes(self):
        self.write(self.path, ELAPSED)
        result = self.check(self.allowed(1))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 matches in 1 allowlisted files", result.stdout)

    def test_allowlist_too_low_fails(self):
        self.write(self.path, ELAPSED + ELAPSED)
        result = self.check(self.allowed(1))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.path}: elapsed-bound: found 2, allowlisted 1", result.stderr)
        self.assertIn(f"{self.path}:4: expect(performance.now() - started).toBeLessThan(50);", result.stderr)

    def test_allowlist_too_high_fails(self):
        self.write(self.path, ELAPSED)
        result = self.check(self.allowed(2))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.path}: elapsed-bound: found 1, allowlisted 2; lower or remove", result.stderr)

    def test_stale_file_fails(self):
        self.write(self.path, ELAPSED)
        subprocess.run(["git", "add", "--", self.path], cwd=self.root, check=True)
        (self.root / self.path).unlink()
        result = self.check(self.allowed(1))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.path}: no such scanned test file; remove the stale entry", result.stderr)

    def test_untracked_test_fails_with_line_and_remediation(self):
        self.write(self.path, ELAPSED)
        self.write(".gitignore", "ignored/\n")
        self.write("packages/plugin/ignored/ignore.test.ts", ELAPSED)
        self.write("packages/dashboard/not-in-scope.test.ts", ELAPSED)
        result = self.check({})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{self.path}:2: expect(performance.now() - started).toBeLessThan(50);", result.stderr)
        self.assertIn("Use a controlled clock", result.stderr)
        self.assertIn("// timing-ok: <reason>", result.stderr)
        self.assertNotIn("ignore.test.ts", result.stderr)
        self.assertNotIn("not-in-scope.test.ts", result.stderr)

    def test_python_tests_are_scanned(self):
        path = "scripts/ci/check-example.test.py"
        self.write(path, "time.sleep(1)\nassert ready")
        result = self.check({})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{path}:1: time.sleep(1)", result.stderr)

    def test_rust_test_sources_are_scanned_but_not_production_and_other_crates(self):
        cases = {
            "crates/demo/src/lib.rs": "fn production() { std::thread::sleep(delay); assert!(ready()); }\n"
                                      "#[cfg(test)] mod inline {\nfn helper() { std::thread::sleep(delay); assert!(ready()); }\n}\n"
                                      '#[cfg(test)]\n#[path = "fixtures.rs"]\nmod fixture;\n',
            "crates/demo/src/fixtures.rs": "fn helper() { std::thread::sleep(delay); assert!(ready()); }",
            "crates/demo/src/writer_tests.rs": "fn helper() { std::thread::sleep(delay); assert!(ready()); }",
            "crates/demo/tests/scenario.rs": "#[test] fn test() { std::thread::sleep(delay); assert!(ready()); }",
            "crates_old/demo/tests/old.rs": "#[test] fn test() { std::thread::sleep(delay); assert!(ready()); }",
        }
        for path, source in cases.items():
            self.write(path, source)
        result = self.check({})
        self.assertEqual(result.returncode, 1, result.stderr)
        for path in list(cases)[1:-1]:
            self.assertIn(f"{path}:1:", result.stderr)
        self.assertIn("crates/demo/src/lib.rs:3:", result.stderr)
        self.assertNotIn("crates/demo/src/lib.rs:1:", result.stderr)
        self.assertNotIn("old.rs", result.stderr)


if __name__ == "__main__":
    unittest.main()
