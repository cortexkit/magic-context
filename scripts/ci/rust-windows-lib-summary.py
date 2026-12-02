#!/usr/bin/env python3
"""Summarize the test steps, excluding setup, queue time, and artifact download."""

import csv
from datetime import datetime
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile


WINDOWS_CONFIG = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-inventory.py")))
WINDOWS_TARGETS = ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")
WINDOWS_MODES = ("default", "live")
INSTALL_STEPS = ("Install native Rust toolchain", "Install cargo-nextest")
BAD_STEP_RESULTS = {"failure", "cancelled", "timed_out"}


def step(job, name):
    return next((entry for entry in job.get("steps", []) if entry["name"] == name), {})


def seconds(entry):
    if not entry.get("started_at") or not entry.get("completed_at"):
        return "—"
    start, end = (datetime.fromisoformat(entry[key].replace("Z", "+00:00"))
                  for key in ("started_at", "completed_at"))
    return str(int((end - start).total_seconds()))


def install_failures(job):
    for name in INSTALL_STEPS:
        conclusion = step(job, name).get("conclusion")
        if conclusion in BAD_STEP_RESULTS:
            yield name, conclusion


def rows(jobs, parts):
    for target in WINDOWS_TARGETS:
        for mode in WINDOWS_MODES:
            key = f"Windows {target} {mode} lib"
            producer = jobs.get(f"Rust ({key} archive)", {})
            archive_built = step(producer, "Publish lib archive").get("conclusion") == "success"
            for part in range(1, parts + 1):
                job = jobs.get(f"Rust ({key} part {part})", {})
                test = step(job, "Run lib partition")
                if not archive_built and test.get("conclusion") in (None, "skipped"):
                    result = "archive not built"
                    if any(install_failures(producer)):
                        result += " (tool install failed)"
                elif not job:
                    result = "job missing"
                elif test.get("conclusion") in (None, "skipped"):
                    result = f"tests not run ({job.get('conclusion') or 'incomplete'})"
                elif test["conclusion"] != "success":
                    result = test["conclusion"]
                else:
                    result = job.get("conclusion") or "incomplete"
                yield target, mode, part, test, job, result


def cargo_rows(outcomes, names):
    for target in WINDOWS_TARGETS:
        for mode in WINDOWS_MODES:
            result = outcomes.get(f"{target}-{mode}")
            if not result or result == "skipped":
                result = "not run"
            for name in names:
                yield target, mode, name, result


def failure_rows(target, mode, part, job):
    attempt = job.get("run_attempt") or os.environ["GITHUB_RUN_ATTEMPT"]
    artifact = f"rust-windows-lib-logs-{target}-{mode}-{part}-{attempt}"
    downloader = Path(__file__).resolve().parents[1] / "download-ci-artifact.py"
    with tempfile.TemporaryDirectory() as location:
        download = subprocess.run([sys.executable, str(downloader), "--artifact-name", artifact,
                                   "--path", location], check=False)
        failures = Path(location) / "non-passing.tsv"
        if download.returncode != 0 or not failures.is_file():
            yield target, mode, str(part), "—", "—", "test evidence unavailable"
            return
        with failures.open(encoding="utf-8", newline="") as file:
            for row in csv.DictReader(file, delimiter="\t"):
                yield target, mode, str(part), row["test"], row["seconds"], row["result"]


def failure_table(failures, profile):
    limits = WINDOWS_CONFIG["windows_limits"](profile)
    yield ""
    yield "| Target | Features | Part | Test | Seconds | Limit (s) | Result |"
    yield "| --- | --- | ---: | --- | ---: | ---: | --- |"
    for target, mode, part, test, elapsed, result in failures:
        limit = str(limits[test] * 60) if result == "TIMEOUT" else "—"
        yield "| " + " | ".join((target, mode, part, test, elapsed, limit, result)) + " |"
    yield ""
    yield "For the failure message, open `lib-run.log` or `junit.xml` in the matching target/features/part log artifact."
    if any(row[-1] == "TIMEOUT" for row in failures):
        yield ""
        yield "For an individual timeout, raise the limit in .config/nextest.toml if the test is not hung."


def main():
    jobs = {job["name"]: job for page in json.load(sys.stdin) for job in page["jobs"]}
    parts = int(sys.argv[1])
    summary = [
        "## Windows Rust library partitions",
        "",
        "| Target | Features | Part | Test step (s) | Result |",
        "| --- | --- | ---: | ---: | --- |",
    ]
    failures = []
    passed = total = 0
    for target, mode, part, test, job, result in rows(jobs, parts):
        total += 1
        passed += result == "success"
        summary.append(f"| {target} | {mode} | {part}/{parts} | {seconds(test)} | {result} |")
        if test.get("conclusion") in BAD_STEP_RESULTS:
            failures.extend(failure_rows(target, mode, part, job))
    summary.extend(["", f"{passed} of {total} parts passed."])
    outcomes = json.loads(os.environ.get("MC_WINDOWS_CARGO_TEST_OUTCOMES") or "{}")
    cargo = list(cargo_rows(outcomes, WINDOWS_CONFIG["windows_cargo_tests"]()))
    cargo_passed = sum(row[-1] == "success" for row in cargo)
    summary.extend(["", "### Cargo-dependent library tests (archive producers)", "",
                    "| Target | Features | Test | Result |", "| --- | --- | --- | --- |"])
    summary.extend("| " + " | ".join(row) + " |" for row in cargo)
    summary.extend(["", f"{cargo_passed} of {len(cargo)} Cargo-dependent library executions passed."])
    if cargo_passed != len(cargo):
        summary.append("See `cargo-lib/cargo-tests.log` and `cargo-lib/junit.xml` in the matching producer log artifact.")
    installs = [(job, name, result) for job, info in jobs.items() for name, result in install_failures(info)]
    if installs:
        summary.extend(["", "### Tool install failures", "", "| Job | Install step | Result |", "| --- | --- | --- |"])
        summary.extend("| " + " | ".join(row) + " |" for row in installs)
    summary.extend(["", "### Failed, timed-out, and interrupted tests"])
    if failures:
        summary.extend(failure_table(failures, WINDOWS_CONFIG["windows_profile"]()))
    else:
        summary.append("No non-passing test outcomes were recorded.")
    output = "\n".join(summary) + "\n"
    print(output, end="")
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as file:
        file.write(output)
    return 0 if total > 0 and passed == total and cargo_passed == len(cargo) else 1


if __name__ == "__main__":
    sys.exit(main())
