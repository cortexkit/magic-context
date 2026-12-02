#!/usr/bin/env python3
"""Report completed tests and surviving in-flight names, even without JUnit."""

from pathlib import Path
import re
import sys
import xml.etree.ElementTree as ET


STATUS = re.compile(r"^\s*(START|PASS|FAIL|ABORT|TIMEOUT|LEAK|LEAK-FAIL|EXECFAIL)"
                    r"\s+\[\s*([\d.]+s)?\s*\]\s+.*?\s*(\S+)\s*$")


def timings(log, junit, expected):
    cases = {}
    for line in log.splitlines():
        match = STATUS.fullmatch(line)
        if not match:
            continue
        outcome, duration, name = match.groups()
        if name in expected:
            cases[name] = (float(duration[:-1]) if duration else None,
                           {"START": "running at cutoff", "LEAK": "PASS"}.get(outcome, outcome))

    if junit is not None:
        for case in junit.iter("testcase"):
            if case.find("skipped") is not None:
                continue
            name = case.attrib["name"]
            outcome = "PASS"
            for kind in ("failure", "error"):
                detail = case.find(kind)
                if detail is not None:
                    outcome = cases.get(name, (None, "FAIL"))[1]
                    if outcome in ("PASS", "running at cutoff"):
                        outcome = "FAIL"
                    if "timeout" in detail.get("type", "").lower():
                        outcome = "TIMEOUT"
                    break
            cases[name] = (float(case.attrib["time"]), outcome)
    return sorted(((name, duration, outcome) for name, (duration, outcome) in cases.items()),
                  key=lambda case: (-(case[1] or 0), case[0]))


def table(cases):
    return "test\tseconds\tresult\n" + "".join(
        f"{name}\t{duration if duration is not None else '—'}\t{outcome}\n"
        for name, duration, outcome in cases
    )


def main():
    logs, junit, names = map(Path, sys.argv[1:])
    log = (logs / "lib-run.log").read_text(encoding="utf-8", errors="replace")
    cases = timings(log, ET.parse(junit) if junit.is_file() else None, set(names.read_text(encoding="utf-8").splitlines()))
    for line in log.splitlines():
        if line.lstrip().startswith("Extracted "):
            print(line.strip())
    (logs / "test-times.tsv").write_text(table(cases), encoding="utf-8")
    (logs / "non-passing.tsv").write_text(table(case for case in cases if case[2] != "PASS"), encoding="utf-8")
    print(table(cases), end="")
    print("Slowest twenty completed tests:")
    print(table([case for case in cases if case[1] is not None][:20]), end="")


if __name__ == "__main__":
    main()
