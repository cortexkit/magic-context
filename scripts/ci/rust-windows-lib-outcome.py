#!/usr/bin/env python3
"""Record the runner's partition outcome before its logs are uploaded."""

import json
import os
from pathlib import Path
import runpy
import sys
import xml.etree.ElementTree as ET


timings = runpy.run_path(str(Path(__file__).with_name("rust-windows-lib-measure.py")))["timings"]
libtest_names = runpy.run_path(str(Path(__file__).resolve().parents[1] / "check-nextest-inventory.py"))["libtest_names"]


def measurements(logs, archive, part):
    names, ignored = archive / f"lib-{part}-names.txt", archive / "cargo-ignored.txt"
    selected = None
    if names.is_file() and ignored.is_file():
        # Match the existing JUnit inventory check: ignored tests need not run.
        selected = set(names.read_text(encoding="utf-8").splitlines()) - set(libtest_names(ignored.read_text(encoding="utf-8")))
    log_path = logs / "lib-run.log"
    log = log_path.read_text(encoding="utf-8", errors="replace") if log_path.is_file() else ""
    junit_path = logs / "junit.xml"
    try:
        junit = ET.parse(junit_path) if junit_path.is_file() else None
        cases = timings(log, junit, selected or set())
    except (ET.ParseError, KeyError, ValueError):
        # A partial report is not proof of execution, but the live log can
        # still identify tests that failed or were running at the cutoff.
        junit = None
        cases = timings(log, None, selected or set())
    executed = None if junit is None else sum(case.find("skipped") is None for case in junit.iter("testcase"))
    return {
        "selected": None if selected is None else len(selected),
        "executed": executed,
        "failed": sum(outcome not in ("PASS", "TIMEOUT", "running at cutoff") for _, _, outcome in cases),
        "timed_out": sum(outcome == "TIMEOUT" for _, _, outcome in cases),
        "interrupted": sum(outcome == "running at cutoff" for _, _, outcome in cases),
    }


def partition_result(env):
    test = env.get("MC_WINDOWS_LIB_OUTCOME")
    if not test or test == "skipped":
        if env.get("MC_WINDOWS_LIB_ARCHIVE") == "failure":
            return "not run", "archive unavailable"
        if env.get("MC_WINDOWS_LIB_DOWNLOAD") == "failure":
            return "not run", "archive download failed"
        return "not run", "setup stopped before the test step"
    if test != "success":
        return test, None
    if env.get("MC_WINDOWS_LIB_CHECK") != "success":
        return "failure", "selected-test check did not pass"
    return "success", None


def main():
    mode, part = sys.argv[1:]
    logs = Path("target/windows-rust-logs")
    outcome, reason = partition_result(os.environ)
    elapsed = logs / "lib-step-seconds.txt"
    record = {
        "target": os.environ["MC_WINDOWS_TARGET"], "mode": mode, "part": int(part),
        "attempt": int(os.environ["GITHUB_RUN_ATTEMPT"]),
        "seconds": int(elapsed.read_text(encoding="utf-8")) if elapsed.is_file() else None,
        "result": outcome, "reason": reason,
        **measurements(logs, Path("ci-windows-rust-lib"), part),
    }
    logs.mkdir(parents=True, exist_ok=True)
    (logs / "outcome.json").write_text(json.dumps(record) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
