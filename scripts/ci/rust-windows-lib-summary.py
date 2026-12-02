#!/usr/bin/env python3
"""Summarize the test steps, excluding setup, queue time, and artifact download."""

import csv
from datetime import datetime
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def step(job, name):
    return next((entry for entry in job.get("steps", []) if entry["name"] == name), {})


def seconds(entry):
    if not entry.get("started_at") or not entry.get("completed_at"):
        return "—"
    start, end = (datetime.fromisoformat(entry[key].replace("Z", "+00:00"))
                  for key in ("started_at", "completed_at"))
    return str(int((end - start).total_seconds()))


def rows(jobs, parts):
    for target in ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"):
        for mode in ("default", "live"):
            key = f"Windows {target} {mode} lib"
            producer = jobs.get(f"Rust ({key} archive)", {})
            archive_built = step(producer, "Publish lib archive").get("conclusion") == "success"
            for part in range(1, parts + 1):
                job = jobs.get(f"Rust ({key} part {part})", {})
                test = step(job, "Run lib partition")
                if not archive_built and test.get("conclusion") in (None, "skipped"):
                    result = "archive not built"
                elif not job:
                    result = "job missing"
                elif test.get("conclusion") in (None, "skipped"):
                    result = f"tests not run ({job.get('conclusion') or 'incomplete'})"
                elif test["conclusion"] != "success":
                    result = test["conclusion"]
                else:
                    result = job.get("conclusion") or "incomplete"
                yield target, mode, part, test, job, result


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
        if test.get("conclusion") in {"failure", "cancelled", "timed_out"}:
            failures.extend(failure_rows(target, mode, part, job))
    summary.extend(["", f"{passed} of {total} parts passed."])
    summary.extend(["", "### Failed, timed-out, and interrupted tests"])
    if failures:
        summary.extend(["", "| Target | Features | Part | Test | Seconds | Result |",
                        "| --- | --- | ---: | --- | ---: | --- |"])
        summary.extend("| " + " | ".join(row) + " |" for row in failures)
    else:
        summary.append("No non-passing test outcomes were recorded.")
    output = "\n".join(summary) + "\n"
    print(output, end="")
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as file:
        file.write(output)
    return 0 if total > 0 and passed == total else 1


if __name__ == "__main__":
    sys.exit(main())
