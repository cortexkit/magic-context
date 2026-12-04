#!/usr/bin/env python3
"""Summarize the test steps, excluding setup, queue time, and artifact download."""

import csv
from datetime import datetime
import json
import os
from pathlib import Path
import runpy
import sys


WINDOWS_CONFIG = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-inventory.py")))
WINDOWS_TARGETS = ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")
WINDOWS_MODES = ("default", "live")
INSTALL_STEPS = ("Install native Rust toolchain", "Install cargo-nextest")
BAD_STEP_RESULTS = {"failure", "cancelled", "timed_out"}
METRICS = ("seconds", "selected", "executed", "failed", "timed_out", "interrupted")


def step(job, name):
    return next((entry for entry in job.get("steps") or () if entry["name"] == name), {})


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


def read_outcome(path, target, mode, part, attempt):
    try:
        record = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return None
    identity = {"target": target, "mode": mode, "part": part, "attempt": attempt}
    if not isinstance(record, dict) or any(type(record.get(key)) is not type(value) or record[key] != value
                                          for key, value in identity.items()):
        raise ValueError("outcome identity does not match the partition")
    if any(record[key] is not None and (type(record[key]) is not int or record[key] < 0) for key in METRICS):
        raise ValueError("invalid outcome counts or duration")
    if record["result"] not in ("success", "not run", *BAD_STEP_RESULTS):
        raise ValueError("invalid outcome result")
    if record["reason"] is not None and not isinstance(record["reason"], str):
        raise ValueError("invalid outcome reason")
    if record["result"] == "success" and (record["selected"] is None or record["selected"] != record["executed"]
                                         or any(record[key] != 0 for key in METRICS[3:])):
        raise ValueError("successful outcome lacks complete passing test counts")
    return record


def archive_failure(producer):
    if step(producer, "Publish lib archive").get("conclusion") == "success":
        return None
    if any(install_failures(producer)):
        return "archive not built (tool install failed)"
    return "archive not built"


def rows(jobs, parts, artifacts, attempt):
    for target in WINDOWS_TARGETS:
        for mode in WINDOWS_MODES:
            key = f"Windows {target} {mode} lib"
            archive = archive_failure(jobs.get(f"Rust ({key} archive)", {}))
            for part in range(1, parts + 1):
                job = jobs.get(f"Rust ({key} part {part})", {})
                conclusion = job.get("conclusion")
                artifact = artifacts / f"rust-windows-lib-logs-{target}-{mode}-{part}-{attempt}"
                try:
                    record = read_outcome(artifact / "outcome.json", target, mode, part, attempt)
                except (KeyError, OSError, ValueError):
                    yield target, mode, part, {}, None, "outcome file invalid"
                    continue
                if record is None:
                    test = step(job, "Run lib partition")
                    test_result = test.get("conclusion")
                    if archive and test_result in (None, "skipped"):
                        result = archive
                    elif test_result == conclusion == "success":
                        result = "success"
                    else:
                        result = f"no outcome file ({conclusion or 'incomplete'})"
                    metrics = {"seconds": seconds(test)}
                    failed = test_result in BAD_STEP_RESULTS
                else:
                    # The runner has the actual step results; GitHub's job API
                    # can still omit those steps even after the job finishes.
                    result = record["result"]
                    failed = result in BAD_STEP_RESULTS
                    metrics = record
                    if result == "success" and conclusion in BAD_STEP_RESULTS and (job.get("run_attempt") or attempt) == attempt:
                        result = f"job failed after its tests passed ({conclusion})"
                    elif result == "not run" and archive:
                        result = archive
                    elif record["reason"]:
                        result += f" ({record['reason']})"
                yield target, mode, part, metrics, artifact if failed else None, result


def cargo_rows(outcomes, names):
    for target in WINDOWS_TARGETS:
        for mode in WINDOWS_MODES:
            result = outcomes.get(f"{target}-{mode}")
            if not result or result == "skipped":
                result = "not run"
            for name in names:
                yield target, mode, name, result


def failure_rows(target, mode, part, artifact):
    failures = artifact / "non-passing.tsv"
    if not failures.is_file():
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
    artifacts = Path(sys.argv[2])
    attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
    summary = [
        "## Windows Rust library partitions",
        "",
        "| Target | Features | Part | Test step (s) | Selected | Executed | Failed | Timed out | Interrupted | Result |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    failures = []
    passed = total = 0
    for target, mode, part, metrics, evidence, result in rows(jobs, parts, artifacts, attempt):
        total += 1
        passed += result == "success"
        counts = " | ".join(str(metrics[key]) if metrics.get(key) is not None else "—" for key in METRICS)
        summary.append(f"| {target} | {mode} | {part}/{parts} | {counts} | {result} |")
        if evidence is not None:
            failures.extend(failure_rows(target, mode, part, evidence))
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
