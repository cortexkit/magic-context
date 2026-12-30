#!/usr/bin/env python3
"""Exercise the archive proof without needing a Windows test executable."""

import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
from typing import Optional
import unittest
import xml.etree.ElementTree as ET


inventory = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-inventory.py")))
check = inventory["check"]
timings = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-measure.py")))["timings"]
summary_script = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-summary.py")))
WINDOWS_MATRIX = [(target, mode) for target in ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")
                  for mode in ("default", "live")]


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
        packages = {"a": "mc-base", "b": "mc-module", "probe": "mc-db"}
        self.write(name + ".json", json.dumps({"rust-suites": {package: {
            "status": "listed", "testcases": {
                test: {"ignored": ignored, "filter-match": {"status": "matches" if test in selected else "mismatch"}}
                for test, ignored in self.names.items() if packages[test] == package
            },
        } for package in ("mc-base", "mc-db", "mc-ports", "mc-search", "mc-share", "mc-view", "mc-summary", "mc-dreamer", "mc-module")}}))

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

    def test_hash_parts_and_cargo_lane_must_form_an_exact_disjoint_inventory(self):
        self.write_selection("lib-1", {"probe"})
        self.write_selection("lib-2", {"b"})
        check(self.directory, 2, cargo_tests=["a"])
        self.assertNotIn("a\n", (self.directory / "lib-1-names.txt").read_text())
        for name in ("absent", "probe"):
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "missing or ignored: " + name):
                check(self.directory, 2, cargo_tests=[name])
        self.write_selection("lib-1", {"a", "probe"})
        with self.assertRaisesRegex(ValueError, "missing, duplicated or changed"):
            check(self.directory, 2, cargo_tests=["a"])

    def test_removed_test_invalidates_its_override(self):
        profile = {"slow-timeout": {"period": "60s", "terminate-after": 4},
                   "overrides": [{"filter": "test(=a) | test(=renamed)"}]}
        with self.assertRaisesRegex(ValueError, r"does not name a listed test: test\(=renamed\)"):
            inventory["windows_limits"](profile, self.names)

    def test_step_cap_reserves_time_after_the_longest_test(self):
        limits = {"ordinary": 4, "crash": 25}
        with self.assertRaisesRegex(ValueError, "cannot fit its 25m test cap"):
            inventory["check_part_budget"]("lib-1", list(limits), limits, 25)
        inventory["check_part_budget"]("lib-1", list(limits), limits, 35)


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

    def test_summary_reports_default_and_named_timeout_limits(self):
        profile = {"slow-timeout": {"period": "60s", "terminate-after": 10}, "overrides": [
            {"filter": "test(=slow)", "slow-timeout": {"period": "60s", "terminate-after": 25}},
            {"filter": "test(=ordinary)", "test-group": "windows-durable"},
        ]}
        failures = [("x64", "live", "1", "slow", "1500.2", "TIMEOUT"),
                    ("x64", "live", "1", "ordinary", "600.2", "TIMEOUT"),
                    ("x64", "live", "1", "unfinished", "—", "running at cutoff")]
        text = "\n".join(summary_script["failure_table"](failures, profile))
        self.assertIn("slow | 1500.2 | 1500 | TIMEOUT", text)
        self.assertIn("ordinary | 600.2 | 600 | TIMEOUT", text)
        self.assertIn("unfinished | — | — | running at cutoff", text)
        self.assertIn("raise the limit in .config/nextest.toml if the test is not hung", text)

    def test_summary_cites_part_logs_for_test_failures_not_timeouts(self):
        profile = {"slow-timeout": {"period": "60s", "terminate-after": 10}, "overrides": []}
        failures = [("x64", "live", "1", "assertion_failure", "208.144", "FAIL")]
        text = "\n".join(summary_script["failure_table"](failures, profile))
        self.assertIn("assertion_failure | 208.144 | — | FAIL", text)
        self.assertIn("`lib-run.log` or `junit.xml`", text)
        self.assertNotIn("raise the limit", text)


class SummaryTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        self.artifacts = self.directory / "artifacts"
        self.artifacts.mkdir()
        self.jobs = []
        self.cargo = {f"{target}-{mode}": "success" for target, mode in WINDOWS_MATRIX}

    def job(self, target, mode, conclusion: Optional[str] = "success", steps=(), leg="part 1", **fields):
        self.jobs.append({"name": f"Rust (Windows {target} {mode} lib {leg})", "conclusion": conclusion,
                          "steps": list(steps), **fields})

    def outcome(self, target, mode, /, **fields):
        artifact = self.artifacts / f"rust-windows-lib-logs-{target}-{mode}-1-2"
        artifact.mkdir(exist_ok=True)
        record = {"target": target, "mode": mode, "part": 1, "attempt": 2, "seconds": 37,
                  "selected": 3, "executed": 3, "failed": 0, "timed_out": 0, "interrupted": 0,
                  "result": "success", "reason": None, **fields}
        (artifact / "outcome.json").write_text(json.dumps(record), encoding="utf-8")
        return artifact

    def summary(self):
        script = Path(__file__).with_name("rust-windows-lib-summary.py")
        report = self.directory / "summary.md"
        report.unlink(missing_ok=True)
        jobs = self.directory / "jobs.json"
        jobs.write_text(json.dumps([{"jobs": self.jobs}]), encoding="utf-8")
        with jobs.open(encoding="utf-8") as job_input:
            result = subprocess.run([sys.executable, str(script), "1", str(self.artifacts)], stdin=job_input,
                                    env={**os.environ, "GITHUB_STEP_SUMMARY": str(report), "GITHUB_RUN_ATTEMPT": "2",
                                         "MC_WINDOWS_CARGO_TEST_OUTCOMES": json.dumps(self.cargo)},
                                    capture_output=True, text=True)
        self.assertTrue(report.is_file(), result.stdout + result.stderr)
        return result.returncode, report.read_text(encoding="utf-8")

    def test_summary_uses_successful_outcomes_when_step_records_lag(self):
        for (target, mode), status in zip(WINDOWS_MATRIX, ("pending", "in_progress", None, "no job")):
            self.outcome(target, mode)
            self.job(target, mode, steps=[{"name": "Publish lib archive", "conclusion": "success"}], leg="archive")
            if status != "no job":
                steps = [{"name": "Run lib partition", "status": status, "conclusion": None}] if status else []
                self.job(target, mode, steps=steps)
        status, text = self.summary()
        self.assertIn("4 of 4 parts passed", text)
        self.assertEqual(status, 0, text)
        for target, mode in WINDOWS_MATRIX:
            self.assertIn(f"{target} | {mode} | 1/1 | 37 | 3 | 3 | 0 | 0 | 0 | success", text)

    def test_summary_flags_job_failure_after_tests_passed(self):
        for target, mode in WINDOWS_MATRIX:
            self.outcome(target, mode)
        for conclusion in ("failure", "cancelled", "timed_out"):
            with self.subTest(conclusion=conclusion):
                self.jobs.clear()
                self.job(*WINDOWS_MATRIX[0], conclusion=conclusion, run_attempt=2)
                self.job(*WINDOWS_MATRIX[1], conclusion="failure", run_attempt=1)
                self.job(*WINDOWS_MATRIX[2], conclusion=None, steps=())
                status, text = self.summary()
                self.assertEqual(status, 1, text)
                self.assertIn("3 of 4 parts passed", text)
                self.assertIn(f"job failed after its tests passed ({conclusion})", text)

    def test_summary_falls_back_to_successful_job_and_step_only_for_missing_outcomes(self):
        for target, mode in WINDOWS_MATRIX:
            self.job(target, mode, steps=[{"name": "Publish lib archive", "conclusion": "success"}], leg="archive")
        for (target, mode), test_result, conclusion in zip(WINDOWS_MATRIX,
                ("success", None, "failure", "success"), ("success", "success", "success", "failure")):
            self.job(target, mode, conclusion=conclusion, steps=[{"name": "Run lib partition", "conclusion": test_result}])
        status, text = self.summary()
        self.assertEqual(status, 1, text)
        self.assertIn("1 of 4 parts passed", text)
        self.assertEqual(text.count("no outcome file (success)"), 2)
        self.assertIn("no outcome file (failure)", text)
        self.assertIn("x86_64-pc-windows-msvc | default | 1/1 | — | — | — | — | — | — | success", text)
        self.assertIn("test evidence unavailable", text)

    def test_summary_does_not_fall_back_for_invalid_outcomes(self):
        for target, mode in WINDOWS_MATRIX:
            self.job(target, mode, steps=[{"name": "Run lib partition", "conclusion": "success"}])
        for fields in ({"target": "other"}, {"mode": "other"}, {"part": 2}, {"attempt": 1}, {"executed": 2}):
            with self.subTest(fields=fields):
                self.outcome(*WINDOWS_MATRIX[0], **fields)
                malformed = self.outcome(*WINDOWS_MATRIX[1]) / "outcome.json"
                malformed.write_text("{", encoding="utf-8")
                status, text = self.summary()
                self.assertEqual(status, 1, text)
                self.assertIn("2 of 4 parts passed", text)
                self.assertEqual(text.count("outcome file invalid"), 2)

    def test_summary_reads_failure_rows_from_the_same_part_artifact(self):
        for target, mode in WINDOWS_MATRIX:
            self.outcome(target, mode)
            self.job(target, mode, steps=[{"name": "Run lib partition", "status": "in_progress"}])
        artifact = self.outcome(*WINDOWS_MATRIX[0], result="failure", executed=2, failed=1, timed_out=1, interrupted=1)
        (artifact / "non-passing.tsv").write_text(
            "test\tseconds\tresult\npanic\t1.25\tFAIL\nslow\t600.1\tTIMEOUT\ncutoff\t—\trunning at cutoff\n", encoding="utf-8")
        status, text = self.summary()
        self.assertEqual(status, 1, text)
        self.assertIn("3 of 4 parts passed", text)
        self.assertIn("x86_64-pc-windows-msvc | default | 1/1 | 37 | 3 | 2 | 1 | 1 | 1 | failure", text)
        for row in ("panic | 1.25 | — | FAIL", "slow | 600.1 | 600 | TIMEOUT", "cutoff | — | — | running at cutoff"):
            self.assertIn(f"x86_64-pc-windows-msvc | default | 1 | {row}", text)

    def test_summary_exits_red_when_no_parts_ran(self):
        status, text = self.summary()
        self.assertEqual(status, 1, text)
        self.assertIn("0 of 4 parts passed", text)
        self.assertIn("archive not built", text)

    def test_summary_reports_install_failure_as_setup(self):
        target, mode = WINDOWS_MATRIX[0]
        self.job(target, mode, conclusion="failure", steps=[{"name": "Install cargo-nextest", "conclusion": "failure"}], leg="archive")
        self.outcome(target, mode, result="not run", reason="archive unavailable", selected=None, executed=None, seconds=None)
        status, text = self.summary()
        self.assertEqual(status, 1, text)
        self.assertIn("archive not built (tool install failed)", text)
        self.assertIn(f"Rust (Windows {target} {mode} lib archive) | Install cargo-nextest | failure", text)
        self.assertIn("No non-passing test outcomes were recorded.", text)

    def test_summary_names_missing_or_failed_cargo_test_even_when_all_parts_pass(self):
        for target, mode in WINDOWS_MATRIX:
            self.job(target, mode, steps=[{"name": "Run lib partition", "conclusion": "success"}])
        del self.cargo["x86_64-pc-windows-msvc-live"]
        for outcome in ("not run", "failure"):
            with self.subTest(outcome=outcome):
                if outcome == "failure":
                    self.cargo["x86_64-pc-windows-msvc-live"] = "failure"
                status, text = self.summary()
                self.assertEqual(status, 1, text)
                self.assertIn("4 of 4 parts passed", text)
                for name in inventory["windows_cargo_tests"]():
                    self.assertIn(f"x86_64-pc-windows-msvc | live | {name} | {outcome}", text)


class OutcomeWriterTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        self.logs = self.directory / "target/windows-rust-logs"
        self.archive = self.directory / "ci-windows-rust-lib"

    def outcome(self, test, check, **fields):
        script = Path(__file__).with_name("rust-windows-lib-outcome.py").resolve()
        result = subprocess.run([sys.executable, str(script), "live", "3"], cwd=self.directory,
                                env={**os.environ, "MC_WINDOWS_TARGET": "aarch64-pc-windows-msvc", "GITHUB_RUN_ATTEMPT": "2",
                                     "MC_WINDOWS_LIB_OUTCOME": test, "MC_WINDOWS_LIB_CHECK": check,
                                     "MC_WINDOWS_LIB_ARCHIVE": "success",
                                     "MC_WINDOWS_LIB_DOWNLOAD": "success", **fields}, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return json.loads((self.logs / "outcome.json").read_text(encoding="utf-8"))

    def fixture(self, names, junit, log=""):
        self.archive.mkdir()
        (self.archive / "lib-3-names.txt").write_text(names + "\nprobe\n", encoding="utf-8")
        (self.archive / "cargo-ignored.txt").write_text("probe: test\n", encoding="utf-8")
        self.logs.mkdir(parents=True)
        (self.logs / "lib-run.log").write_text(log, encoding="utf-8")
        (self.logs / "junit.xml").write_text(junit, encoding="utf-8")
        (self.logs / "lib-step-seconds.txt").write_text("39\n", encoding="utf-8")

    def test_writer_requires_both_successful_steps_and_counts_runnable_tests(self):
        self.fixture("one\ntwo", '<testsuite><testcase name="one" time="1.0"/><testcase name="two" time="2.0"/></testsuite>')
        record = self.outcome("success", "success")
        self.assertEqual(record, {"target": "aarch64-pc-windows-msvc", "mode": "live", "part": 3,
                                  "attempt": 2, "seconds": 39, "selected": 2, "executed": 2,
                                  "failed": 0, "timed_out": 0, "interrupted": 0, "result": "success", "reason": None})
        for test, check in (("failure", "success"), ("success", "failure"), ("success", "skipped")):
            with self.subTest(test=test, check=check):
                self.assertEqual(self.outcome(test, check)["result"], "failure")

    def test_writer_counts_failed_timed_out_and_interrupted_tests(self):
        self.fixture("panic\nslow\ncutoff", '''<testsuite>
            <testcase name="panic" time="1.25"><failure/></testcase>
            <testcase name="slow" time="600.1"><error type="timeout"/></testcase>
            <testcase name="cutoff" time="0"><skipped/></testcase></testsuite>''',
                     " START [         ] mc-module (3/3) cutoff\n")
        record = self.outcome("failure", "failure")
        self.assertEqual((record["selected"], record["executed"]), (3, 2))
        self.assertEqual((record["failed"], record["timed_out"], record["interrupted"]), (1, 1, 1))
        self.assertEqual(record["result"], "failure")

    def test_writer_records_why_a_skipped_test_step_did_not_start(self):
        record = self.outcome("skipped", "skipped", MC_WINDOWS_LIB_ARCHIVE="failure", MC_WINDOWS_LIB_DOWNLOAD="skipped")
        self.assertEqual((record["result"], record["reason"]), ("not run", "archive unavailable"))
        self.assertEqual((record["selected"], record["executed"], record["seconds"]), (None, None, None))

    def test_inventory_step_writes_the_outcome_even_when_the_check_fails(self):
        self.fixture("expected", "")
        root = Path(__file__).resolve().parents[2]
        (self.directory / "scripts").symlink_to(root / "scripts", target_is_directory=True)
        junit = self.directory / "target/nextest/ci-windows/junit.xml"
        junit.parent.mkdir(parents=True)
        for name, result, status in (("expected", "success", 0), ("different", "failure", 1)):
            with self.subTest(name=name):
                junit.write_text(f'<testsuite><testcase name="{name}" time="1.0"/></testsuite>', encoding="utf-8")
                command = subprocess.run(["bash", "scripts/ci/rust-windows-lib-results.sh", "3"], cwd=self.directory,
                                         env={**os.environ, "MC_WINDOWS_TARGET": "aarch64-pc-windows-msvc",
                                              "GITHUB_RUN_ATTEMPT": "2", "MC_WINDOWS_LIB_MODE": "live",
                                              "MC_WINDOWS_LIB_OUTCOME": "success"}, capture_output=True, text=True)
                self.assertEqual(command.returncode, status, command.stdout + command.stderr)
                record = json.loads((self.logs / "outcome.json").read_text(encoding="utf-8"))
                self.assertEqual((record["result"], record["selected"], record["executed"], record["seconds"]), (result, 1, 1, 39))


def windows_fixture(root, scratch):
    checkout = scratch / "checkout"
    checkout.mkdir()
    bin_dir = scratch / "bin"
    bin_dir.mkdir()
    compiler_dir = scratch / "compiler tools"
    compiler_dir.mkdir()
    for package in ("mc-base", "mc-db", "mc-ports", "mc-search", "mc-share", "mc-view", "mc-summary", "mc-dreamer", "mc-module"):
        (checkout / "crates" / package).mkdir(parents=True)
    (checkout / "scripts").symlink_to(root / "scripts", target_is_directory=True)

    def stub(name, text, directory=bin_dir):
        path = directory / name
        path.write_text("#!/usr/bin/env bash\nset -euo pipefail\n" + text)
        path.chmod(0o755)

    stub("cygpath", 'realpath -m "$2"\n')
    stub("pwsh.exe", 'test "$HOME" = "$RUNNER_TEMP"\ntest "$USERPROFILE" = "$RUNNER_TEMP"\n')
    stub("git", "exit 0\n")
    target = "x86_64-pc-windows-msvc"
    stub("cargo", 'printf "Unexpected Cargo invocation\\n" >&2\nexit 1\n', compiler_dir)
    stub("rustc", f"printf 'rustc 1.100.0\\nhost: {target}\\n'\n", compiler_dir)
    stub("rustup", 'test "$*" = "run $RUSTUP_TOOLCHAIN rustc -vV"\nexec rustc -vV\n', compiler_dir)
    env = {**os.environ, "GITHUB_WORKSPACE": str(checkout), "GITHUB_SHA": "commit",
           "RUNNER_TEMP": str(scratch), "HOME": str(scratch), "USERPROFILE": str(scratch), "MC_WINDOWS_TARGET": target,
           "MC_WINDOWS_LIB_PARTS": "10", "MC_WINDOWS_LIB_STEP_CAPS": "[0,31,30,30,30,30,30,30,30,30,30]",
           "RUNNER_ARCH": "X64", "RUSTUP_TOOLCHAIN": f"stable-{target}",
           "CARGO": str(compiler_dir / "cargo"), "RUSTC": str(compiler_dir / "rustc"),
           "PATH": os.pathsep.join((str(bin_dir), str(compiler_dir), os.environ["PATH"]))}
    return checkout, env, stub


def downloaded_archive_fixture(checkout, env, stub):
    archive = checkout / "ci-windows-rust-lib"
    archive.mkdir()
    target = env["MC_WINDOWS_TARGET"]
    stub("mc_module-0a1b2c3d4e5f6071.exe", 'test "$PWD" = "$GITHUB_WORKSPACE/crates/mc-module"\nprintf "running 1 test\\n"\n')
    stub("mc_db-0a1b2c3d4e5f6071.exe", 'test "$PWD" = "$GITHUB_WORKSPACE/crates/mc-db"\nprintf "running 1 test\\n"\n')
    (archive / "cargo-nextest.exe").write_text('''#!/usr/bin/env bash
set -euo pipefail
test "$1" = nextest
for tool in cargo rustc rustup; do
    if command -v "$tool"; then printf '%s still on PATH\\n' "$tool" >&2; exit 1; fi
done
test -z "${CARGO:-}${RUSTC:-}${RUSTUP_TOOLCHAIN:-}"
subcommand=$2
if [[ $subcommand == --version ]]; then printf 'cargo-nextest 0.9.152\\n'; exit 0; fi
while (( $# > 0 )); do
    case "$1" in
        --workspace-remap) test "$2" = "$GITHUB_WORKSPACE"; shift ;;
        --extract-to)
            if [[ ! -d $2 ]]; then printf 'extract destination missing: %s\\n' "$2" >&2; exit 1; fi
            shift ;;
    esac
    shift
done
if [[ $subcommand == list ]]; then
    cat "$GITHUB_WORKSPACE/probe-suites.json"
fi
if [[ $subcommand == run ]]; then
    test -z "${CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER:-}"
    [[ $HOME == "$RUNNER_TEMP"/mc-windows.* ]]
    test "$HOME" = "$MC_WINDOWS_TEST_HOME"
    test "$USERPROFILE" = "$HOME"
    test "$XDG_DATA_HOME" = "$HOME/data"
    test "$XDG_CONFIG_HOME" = "$HOME/config"
    test "$LOCALAPPDATA" = "$HOME/local"
    test "$APPDATA" = "$HOME/roaming"
    cd "$GITHUB_WORKSPACE/crates/mc-module"
    mc_module-0a1b2c3d4e5f6071.exe
fi
''')
    # The probes take each test's library from the inventory, so the fixture
    # spreads the names that the script lists over two of them.
    script = (checkout / "scripts/ci/rust-windows-lib-probes.sh").read_text(encoding="utf-8")
    suites = {package: {"binary-path": "none", "testcases": {}} for package in ("mc-base", "mc-ports", "mc-search", "mc-share", "mc-view", "mc-summary", "mc-dreamer")}
    for package, chosen in (("mc-module", False), ("mc-db", True)):
        program = Path(env["PATH"].split(os.pathsep)[0]) / (package.replace("-", "_") + "-0a1b2c3d4e5f6071.exe")
        names = [name for name in re.findall(r"^probe \S+ \S+ (\S+)", script, re.M) if name.startswith("context_db::") == chosen]
        suites[package] = {"binary-path": str(program), "testcases": {name: {} for name in names}}
    (checkout / "probe-suites.json").write_text(json.dumps({"rust-suites": suites}))
    (archive / "archive.tar.zst").write_bytes(b"mock archive")
    for file, manifest in (("archive.tar.zst", "archive.sha256"), ("cargo-nextest.exe", "cargo-nextest.sha256")):
        (archive / manifest).write_bytes(subprocess.check_output(["sha256sum", file], cwd=archive))
    (archive / "identity.txt").write_text(f"commit\n{target}\ndefault\n{checkout}\n")
    (archive / "rustc.txt").write_text(f"rustc 1.100.1\nhost: {target}\n")
    (archive / "lib-1-names.txt").write_text("mock_test\n")
    (archive / "cargo-ignored.txt").write_text("0 tests, 0 benchmarks\n")
    return archive


class FreshCheckoutTests(unittest.TestCase):
    def test_each_library_runs_only_in_the_folder_of_its_own_crate(self):
        root = Path(__file__).resolve().parents[2]
        with tempfile.TemporaryDirectory() as scratch:
            checkout, env, stub = windows_fixture(root, Path(scratch))
            crates = (checkout / "crates").resolve()
            env |= {"MC_WINDOWS_TEST_CRATES": str(crates), "MC_WINDOWS_TEST_HOME": scratch}
            for package in ("mc-base", "mc-db", "mc-ports", "mc-search", "mc-share", "mc-view", "mc-summary", "mc-dreamer", "mc-module"):
                program = package.replace("-", "_") + "-0123456789abcdef.exe"
                stub(program, 'printf "ran\\n"\n')
                for folder in ("mc-base", "mc-module"):
                    with self.subTest(package=package, folder=folder):
                        result = subprocess.run(
                            ["bash", str(root / "scripts/ci/rust-windows-home.sh"), "run-test",
                             str(Path(scratch) / "bin" / program), "--list"],
                            cwd=crates / folder, env=env, capture_output=True, text=True)
                        own = folder == package
                        self.assertEqual((result.returncode, result.stdout), (0, "ran\n") if own else (2, ""), result.stderr)
                        if not own:
                            self.assertIn(f"Expected the test working directory {crates / package}", result.stderr)

    def test_a_probe_whose_test_is_in_no_library_fails_by_name(self):
        root = Path(__file__).resolve().parents[2]
        with tempfile.TemporaryDirectory() as scratch:
            checkout, env, stub = windows_fixture(root, Path(scratch))
            downloaded_archive_fixture(checkout, env, stub)
            inventory = checkout / "probe-suites.json"
            suites = json.loads(inventory.read_text())
            tests = suites["rust-suites"]["mc-module"]["testcases"]
            missing = next(name for name in tests if name.startswith("child_scopes::"))
            del tests[missing]
            inventory.write_text(json.dumps(suites))
            result = subprocess.run(["bash", "scripts/ci/rust-windows-lib-probes.sh"], cwd=checkout,
                                    env=env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            log = (checkout / "target/windows-rust-logs/probe-child-workdir.log").read_text()
            self.assertIn(f"Expected one library with the test {missing}, found 0", log)

    def test_both_consumers_use_the_archive_without_the_image_compiler(self):
        root = Path(__file__).resolve().parents[2]
        for lane, args in [("part", ["default", "1"]), ("probes", [])]:
            with self.subTest(lane=lane), tempfile.TemporaryDirectory() as scratch:
                checkout, env, stub = windows_fixture(root, Path(scratch))
                downloaded_archive_fixture(checkout, env, stub)
                self.assertFalse((checkout / "target").exists())
                result = subprocess.run(["bash", f"scripts/ci/rust-windows-lib-{lane}.sh", *args], cwd=checkout,
                                        env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                logs = checkout / "target/windows-rust-logs"
                log = logs / ("lib-run.log" if lane == "part" else "extract-archive.log")
                self.assertTrue(log.is_file(), f"{lane} never ran from the fresh extraction directory")
                if lane == "part":
                    run_log = log.read_text()
                    # The 31-minute fixture cap for part 1 leaves one minute to report and clean up.
                    self.assertTrue(run_log.startswith("+ with_windows_test_home bounded 30m "), run_log)
                    self.assertIn("running 1 test", run_log)
                    self.assertGreaterEqual(int((logs / "lib-step-seconds.txt").read_text()), 0)
                    self.assertIn("cleanup_exit\n0\t0\tnot-needed\t0", (logs / "cleanup-result.tsv").read_text())
                verification = (logs / "verify-archive.log").read_text()
                self.assertIn("Producer rustc -vV:\nrustc 1.100.1", verification)
                self.assertIn("cargo-nextest 0.9.152", verification)

    def test_consumer_rejects_an_archive_for_the_wrong_runner_architecture(self):
        root = Path(__file__).resolve().parents[2]
        with tempfile.TemporaryDirectory() as scratch:
            checkout, env, stub = windows_fixture(root, Path(scratch))
            downloaded_archive_fixture(checkout, env, stub)
            env["RUNNER_ARCH"] = "ARM64"
            result = subprocess.run(["bash", "scripts/ci/rust-windows-lib-part.sh", "default", "1"], cwd=checkout,
                                    env=env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("x86_64-pc-windows-msvc is not the native runner target aarch64-pc-windows-msvc", result.stdout)
            self.assertFalse((checkout / "target/windows-rust-extracted").exists())

    def test_both_consumers_reject_corrupt_nextest_before_execution(self):
        root = Path(__file__).resolve().parents[2]
        for lane, args in [("part", ["default", "1"]), ("probes", [])]:
            with self.subTest(lane=lane), tempfile.TemporaryDirectory() as scratch:
                checkout, env, stub = windows_fixture(root, Path(scratch))
                archive = downloaded_archive_fixture(checkout, env, stub)
                with (archive / "cargo-nextest.exe").open("a") as binary:
                    binary.write("touch nextest-ran\n")
                result = subprocess.run(["bash", f"scripts/ci/rust-windows-lib-{lane}.sh", *args], cwd=checkout,
                                        env=env, capture_output=True, text=True)
                log = checkout / "target/windows-rust-logs/verify-archive.log"
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("cargo-nextest.exe: FAILED", log.read_text())
                self.assertFalse((checkout / "nextest-ran").exists())

    def test_producer_cargo_test_reuses_archive_and_requires_exactly_one_named_pass(self):
        root = Path(__file__).resolve().parents[2]
        names = inventory["windows_cargo_tests"]()
        for outcome in ("one", "zero", "two", "wrong-name", "failed"):
            with self.subTest(outcome=outcome), tempfile.TemporaryDirectory() as scratch:
                checkout, env, stub = windows_fixture(root, Path(scratch))
                archive = checkout / "ci-windows-rust-lib"
                archive.mkdir()
                stub("cargo-nextest.exe", '''[[ $1 == nextest && $2 == run && $3 == --archive-file ]]
test "${@: -2:1}" = -E
test "${!#}" = "$TEST_FILTER"
command -v cargo
mkdir -p target/nextest/ci-windows
printf '%s\\n' "$TEST_JUNIT" > target/nextest/ci-windows/junit.xml
''', archive)
                suite = ET.Element("testsuite")
                executed = {"one": names, "zero": [], "two": names + names,
                            "wrong-name": ["other"], "failed": names}[outcome]
                for name in executed:
                    case = ET.SubElement(suite, "testcase", name=name)
                    if outcome == "failed":
                        ET.SubElement(case, "failure")
                env.update(TEST_FILTER=" | ".join(f"test(={name})" for name in names),
                           TEST_JUNIT=ET.tostring(suite, encoding="unicode"))
                result = subprocess.run(["bash", "scripts/ci/rust-windows-lib-archive.sh", "live", "cargo-lib"],
                                        cwd=checkout, env=env, capture_output=True, text=True)
                for name in names:
                    if outcome == "one":
                        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                        self.assertIn(f"PASS: Cargo-dependent library test ran exactly once: {name}", result.stdout)
                    else:
                        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                        self.assertIn(f"Cargo-dependent library test did not pass: {name}" if outcome == "failed" else name,
                                      result.stdout)

    def test_integration_lanes_execute_each_target_once(self):
        root = Path(__file__).resolve().parents[2]
        tests = "crates/mc-module/tests"
        expected = sorted(path.stem for path in (root / tests).glob("*.rs"))
        for mode in ("default", "live"):
            executed = []
            for lane in ("non-lib", "scenarios"):
                with self.subTest(mode=mode, lane=lane), tempfile.TemporaryDirectory() as scratch:
                    checkout, env, stub = windows_fixture(root, Path(scratch))
                    stub("cargo", "exit 0\n")
                    (checkout / tests).mkdir()
                    for test in expected:
                        (checkout / tests / (test + ".rs")).touch()
                    result = subprocess.run(["bash", "scripts/ci/rust-windows-build-and-test.sh", mode, lane],
                                            cwd=checkout, env=env, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    results = checkout / "target/windows-rust-logs/results.tsv"
                    commands = (line.split("\t", 1)[0] for line in results.read_text().splitlines())
                    prefix = f"module-{mode}-test-integration-"
                    executed.extend(name.removeprefix(prefix) for name in commands if name.startswith(prefix))
            self.assertEqual(sorted(executed), expected)


if __name__ == "__main__":
    unittest.main(verbosity=2)
