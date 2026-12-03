#!/usr/bin/env python3
"""Exercise the archive proof without needing a Windows test executable."""

import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET


inventory = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-inventory.py")))
check = inventory["check"]
timings = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-measure.py")))["timings"]
summary_script = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-summary.py")))
rows = summary_script["rows"]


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

    def test_summary_distinguishes_archive_failure_from_part_failure(self):
        key = "Windows x86_64-pc-windows-msvc default lib"
        job = {"conclusion": "failure", "steps": [{"name": "Run lib partition", "conclusion": "skipped"}]}
        self.assertEqual(next(rows({f"Rust ({key} part 1)": job}, 1))[-1], "archive not built")
        job["steps"][0]["conclusion"] = "failure"
        producer = {"steps": [{"name": "Publish lib archive", "conclusion": "success"}]}
        self.assertEqual(next(rows({f"Rust ({key} archive)": producer, f"Rust ({key} part 1)": job}, 1))[-1], "failure")

    def test_summary_exits_red_when_no_parts_ran(self):
        script = Path(__file__).with_name("rust-windows-lib-summary.py")
        with tempfile.TemporaryDirectory() as scratch:
            summary = Path(scratch) / "summary.md"
            result = subprocess.run([sys.executable, str(script), "1"], input='[{"jobs":[]}]',
                                    env={**os.environ, "GITHUB_STEP_SUMMARY": str(summary)}, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertIn("0 of 4 parts passed", summary.read_text(encoding="utf-8"))

    def test_summary_names_missing_or_failed_cargo_test_even_when_all_parts_pass(self):
        script = Path(__file__).with_name("rust-windows-lib-summary.py")
        jobs = []
        outputs = {}
        for target in ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"):
            for mode in ("default", "live"):
                key = f"Rust (Windows {target} {mode}"
                jobs.append({"name": key + " lib part 1)", "conclusion": "success",
                             "steps": [{"name": "Run lib partition", "conclusion": "success"}]})
                jobs.append({"name": key + " lib archive)", "conclusion": "success",
                             "steps": [{"name": "Publish lib archive", "conclusion": "success"},
                                       {"name": "Run Cargo-dependent library tests", "conclusion": "success"}]})
                if (target, mode) != ("x86_64-pc-windows-msvc", "live"):
                    outputs[f"{target}-{mode}"] = "success"
        for outcome in ("not run", "failure"):
            with self.subTest(outcome=outcome), tempfile.TemporaryDirectory() as scratch:
                summary = Path(scratch) / "summary.md"
                if outcome == "failure":
                    outputs["x86_64-pc-windows-msvc-live"] = "failure"
                result = subprocess.run([sys.executable, str(script), "1"], input=json.dumps([{"jobs": jobs}]),
                                        env={**os.environ, "GITHUB_STEP_SUMMARY": str(summary),
                                             "MC_WINDOWS_CARGO_TEST_OUTCOMES": json.dumps(outputs)},
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                text = summary.read_text(encoding="utf-8")
                self.assertIn("4 of 4 parts passed", text)
                for name in inventory["windows_cargo_tests"]():
                    self.assertIn(f"x86_64-pc-windows-msvc | live | {name} | {outcome}", text)

    def test_summary_reports_install_failure_as_setup(self):
        script = Path(__file__).with_name("rust-windows-lib-summary.py")
        producer = "Rust (Windows x86_64-pc-windows-msvc default lib archive)"
        jobs = [{"jobs": [{"name": producer, "steps": [{"name": "Install cargo-nextest", "conclusion": "failure"}]}]}]
        with tempfile.TemporaryDirectory() as scratch:
            summary = Path(scratch) / "summary.md"
            result = subprocess.run([sys.executable, str(script), "1"], input=json.dumps(jobs),
                                    env={**os.environ, "GITHUB_STEP_SUMMARY": str(summary)}, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            text = summary.read_text(encoding="utf-8")
            self.assertIn("archive not built (tool install failed)", text)
            self.assertIn(f"{producer} | Install cargo-nextest | failure", text)
            self.assertIn("No non-passing test outcomes were recorded.", text)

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


def windows_fixture(root, scratch):
    checkout = scratch / "checkout"
    checkout.mkdir()
    bin_dir = scratch / "bin"
    bin_dir.mkdir()
    compiler_dir = scratch / "compiler tools"
    compiler_dir.mkdir()
    (checkout / "crates/mc-module").mkdir(parents=True)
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
           "MC_WINDOWS_LIB_PARTS": "10", "MC_WINDOWS_LIB_STEP_CAPS": "[0,33,34,18,18,21,18,18,18,32,33]",
           "RUNNER_ARCH": "X64", "RUSTUP_TOOLCHAIN": f"stable-{target}",
           "CARGO": str(compiler_dir / "cargo"), "RUSTC": str(compiler_dir / "rustc"),
           "PATH": os.pathsep.join((str(bin_dir), str(compiler_dir), os.environ["PATH"]))}
    return checkout, env, stub


def downloaded_archive_fixture(checkout, env, stub):
    archive = checkout / "ci-windows-rust-lib"
    archive.mkdir()
    target = env["MC_WINDOWS_TARGET"]
    stub("mc-module.exe", 'test "$PWD" = "$GITHUB_WORKSPACE/crates/mc-module"\nprintf "running 1 test\\n"\n')
    (archive / "cargo-nextest.exe").write_text('''#!/usr/bin/env bash
set -euo pipefail
test "$1" = nextest
for tool in cargo rustc rustup; do
    if command -v "$tool"; then printf '%s still on PATH\\n' "$tool" >&2; exit 1; fi
done
test -z "${CARGO:-}${RUSTC:-}${RUSTUP_TOOLCHAIN:-}"
subcommand=$2
if [[ $subcommand == --version ]]; then printf 'cargo-nextest 0.9.138\\n'; exit 0; fi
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
    printf '{"rust-suites":{"mc-module":{"binary-path":"%s"}}}\\n' "$(command -v mc-module.exe)"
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
    mc-module.exe
fi
''')
    (archive / "archive.tar.zst").write_bytes(b"mock archive")
    for file, manifest in (("archive.tar.zst", "archive.sha256"), ("cargo-nextest.exe", "cargo-nextest.sha256")):
        (archive / manifest).write_bytes(subprocess.check_output(["sha256sum", file], cwd=archive))
    (archive / "identity.txt").write_text(f"commit\n{target}\ndefault\n{checkout}\n")
    (archive / "rustc.txt").write_text(f"rustc 1.100.1\nhost: {target}\n")
    (archive / "lib-1-names.txt").write_text("mock_test\n")
    (archive / "cargo-ignored.txt").write_text("0 tests, 0 benchmarks\n")
    return archive


class FreshCheckoutTests(unittest.TestCase):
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
                    self.assertIn("running 1 test", log.read_text())
                    self.assertIn("cleanup_exit\n0\t0\tnot-needed\t0", (logs / "cleanup-result.tsv").read_text())
                verification = (logs / "verify-archive.log").read_text()
                self.assertIn("Producer rustc -vV:\nrustc 1.100.1", verification)
                self.assertIn("cargo-nextest 0.9.138", verification)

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
