#!/usr/bin/env python3
"""Ratchet down tests whose assertions depend on a real clock."""

from collections import defaultdict
from dataclasses import dataclass
import json
from pathlib import Path
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parent.parent
ALLOWLIST = "scripts/test-timing-allowlist.json"
SCOPES = ("packages/plugin", "packages/pi-plugin", "packages/cli", "packages/e2e-tests", "scripts")
ADVICE = {
    "elapsed-bound": "Use a controlled clock for elapsed time, or count work instead of timing it.",
    "sleep-before-assert": "Wait for an observable signal instead of giving the work a fixed time to finish.",
    "timed-negative": "Use a controlled clock or an explicit completion signal to prove that nothing happened.",
}

IDENT = r"[A-Za-z_$][\w$]*"
CLOCK_READ = re.compile(
    r"\b(?:(?:Date|performance)\.now|process\.hrtime(?:\.bigint)?|Bun\.nanoseconds|"
    r"time\.(?:time|monotonic|perf_counter)(?:_ns)?)\s*\("
)
ASSIGN = re.compile(rf"^\s*(?:(?:const|let|var)\s+)?({IDENT})(?:\s*:\s*[\w.]+)?\s*=(?!=|>)\s*(.*)")
ASSERT = re.compile(r"\b(?:expect|assert)(?:\.[\w]+)?\s*\(|\bself\.assert\w*\s*\(|^\s*assert\s+")
BOUND = re.compile(
    r"\.toBe(?:Less|Greater)Than(?:OrEqual)?\s*\(|\b(?:assertLess(?:Equal)?|assertGreater(?:Equal)?)\s*\(|"
    r"(?<![=<>-])[<>]=?(?![=<>])"
)
NEGATIVE = re.compile(
    r"\.not\.to\w+\s*\(|\.toBe(?:Undefined|Null|Falsy)\s*\(|"
    r"\.to(?:Be|Equal|HaveLength|HaveBeenCalledTimes)\s*\(\s*(?:false|undefined|null|0|\[\])\s*\)|"
    r"\.assert(?:False|IsNone|NotIn)\s*\(|^\s*assert\s+not\b"
)
TIMEOUT_SENTINEL = re.compile(r"\.to(?:Be|Equal)\(\s*['\"](?:timeout|timed out|pending|absent)['\"]\s*\)")
PYTHON_NEGATIVE_WAIT = re.compile(
    rf"\b(?:assert\s+not\s+|self\.assertFalse\(\s*){IDENT}(?:\.{IDENT})*\.wait\(\s*(?:timeout\s*=\s*)?"
    r"(?!None\b)[\w.]+"
)
BOUNDARY = re.compile(r"^\s*(?:(?:test|it|describe)(?:\.\w+)?\s*\(|(?:async\s+)?def\s+\w+\()")
PROMISE_TIMER = r"new\s+Promise(?:<[^>]+>)?\s*\([^;]*?=>\s*\{?\s*setTimeout\s*\(\s*[^,]+,\s*"
TIMER_IMPORT = re.compile(r"\bfrom\s+['\"](?:node:)?timers/promises['\"]")
EXEMPTION = re.compile(r"\s*timing-ok:\s*(.*?)\s*$")
WORDS = re.compile(rf"(?<![\w$.]){IDENT}")
PROMISIFIED_TIMEOUT = re.compile(rf"\b({IDENT})\s*=\s*promisify\s*\(\s*setTimeout\s*\)")
AWAIT_PROMISE = re.compile(r"\bawait\s+new\s+Promise\b")
RACE = re.compile(r"\bPromise\.race\s*\(")
POLL = re.compile(r"\s*(?:while|for)\b")
DIFFERENCE = re.compile(r"(?<![=-])-(?![-=>])")
HRTIME_DELTA = re.compile(rf"\bprocess\.hrtime\s*\(\s*{IDENT}\s*\)")
ZERO = re.compile(r"0(?:\.0+)?\s*(?=[,)])")
OUTCOME_WAIT = re.compile(r"\bawait\s+(?:[\w.]+\.)?waitFor\w*\s*\(")
NEARBY_LINES = 8


@dataclass(frozen=True)
class Match:
    line: int
    kind: str
    text: str


def test_paths(root):
    # Include new, untracked tests but not ignored build output or installed dependencies.
    listing = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *SCOPES],
        cwd=root,
    )
    for path in sorted(set(listing.decode("utf-8").split("\0"))):
        is_test = path.endswith((".test.ts", ".test.tsx")) or (
            path.startswith("scripts/") and (
                path.endswith((".test.py", "_test.py")) or Path(path).match("test_*.py")
            )
        )
        if is_test and (root / path).is_file():
            yield path


def source_lines(text, python):
    """Mask obvious quoted text and comments; keep the trailing comment separate."""
    tokens = re.compile(r"'''|\"\"\"|'|\"|#" if python else r"//|/\*|'|\"|`")
    terminator = None
    for line in text.splitlines():
        code = []
        offset = 0
        comment = None
        while offset < len(line):
            if terminator:
                end = terminator.search(line, offset)
                stop = end.end() if end else len(line)
                code.append(" " * (stop - offset))
                offset = stop
                if end and not end.lastindex:
                    terminator = None
                continue
            token = tokens.search(line, offset)
            if not token:
                code.append(line[offset:])
                break
            code.append(line[offset:token.start()])
            mark = token[0]
            offset = token.end()
            if mark in {"#", "//"}:
                comment = line[offset:]
                break
            code.append(" " * len(mark))
            if mark == "/*":
                terminator = re.compile(r"\*/")
            elif len(mark) == 3 or mark == "`":
                terminator = re.compile(r"(\\.)|" + re.escape(mark))
            else:
                quoted = re.match(r"(?:\\.|[^\\" + mark + r"])*" + mark, line[offset:])
                if quoted:
                    code.append(" " * quoted.end())
                    offset += quoted.end()
        yield line, "".join(code).rstrip(), comment


def sleep_patterns(lines, python):
    if python:
        return re.compile(r"\b(?:time\.)?sleep\s*\(\s*"), None
    callees = {r"Bun\.sleep", "sleep"}
    for raw, code, _ in lines:
        if code.lstrip().startswith("import ") and TIMER_IMPORT.search(raw):
            for name in re.finditer(rf"\bsetTimeout(?:\s+as\s+({IDENT}))?\b", code):
                callees.add(re.escape(name[1] or "setTimeout"))
            for name in re.finditer(rf"\*\s+as\s+({IDENT})", code):
                callees.add(re.escape(name[1]) + r"\.setTimeout")
        if "promisify" in code:
            for name in PROMISIFIED_TIMEOUT.finditer(code):
                callees.add(re.escape(name[1]))
    timer = r"(?:" + "|".join(sorted(callees)) + r")\s*\(\s*|" + PROMISE_TIMER
    return re.compile(r"\bawait\s+(?:" + timer + ")"), re.compile(r"\b(?:" + timer + ")")


def duration(expression, samples, durations):
    has_delta = "-" in expression and DIFFERENCE.search(expression)
    if has_delta and CLOCK_READ.search(expression):
        return True
    if "hrtime" in expression and HRTIME_DELTA.search(expression):
        return True
    if durations or (samples and has_delta):
        names = set(WORDS.findall(expression))
        return bool(names & durations or (has_delta and names & samples))
    return False


def assert_text(lines, index):
    """Include a few continuation lines for a wrapped expect/assert call."""
    raw, line, _ = lines[index]
    for raw_following, following, _ in lines[index + 1:index + 7]:
        if BOUNDARY.search(following) or ASSERT.search(following):
            break
        if line.count("(") <= line.count(")") and not following.lstrip().startswith("."):
            break
        line += " " + following.strip()
        raw += " " + raw_following.strip()
    return line, raw


def assertion_after(lines, index, same_line_offset=0):
    code = lines[index][1]
    indent = len(code) - len(code.lstrip())
    end = min(index + NEARBY_LINES + 1, len(lines))
    for following in range(index, end):
        step = lines[following][1]
        if following != index and (
            BOUNDARY.search(step) or (step.strip() and len(step) - len(step.lstrip()) < indent)
            or re.match(r"\s*(?:return|throw)\b", step) or OUTCOME_WAIT.search(step)
        ):
            break
        if ASSERT.search(step, same_line_offset if following == index else 0):
            return assert_text(lines, following)
    return "", ""


def scan(text, python=False):
    # Avoid examining each line of a file that cannot contain any timing pattern.
    has_clocks = bool(CLOCK_READ.search(text))
    has_sleeps = "sleep" in text or (not python and "setTimeout" in text)
    has_negative_waits = python and bool(PYTHON_NEGATIVE_WAIT.search(text))
    if not (has_clocks or has_sleeps or has_negative_waits or "timing-ok:" in text):
        return [], []
    lines = list(source_lines(text, python))
    sleep, race_timer = sleep_patterns(lines, python) if has_sleeps else (None, None)
    samples, durations = set(), set()
    matches, errors = [], []
    for index, (raw, code, comment) in enumerate(lines):
        exemption = EXEMPTION.fullmatch(comment) if code and comment else None
        if exemption and not exemption[1]:
            errors.append(index + 1)
        if (samples or durations) and BOUNDARY.search(code):
            samples.clear()
            durations.clear()
        clock_candidate = has_clocks and (".now" in code or "hrtime" in code or "nanoseconds" in code or "time." in code)
        assignment = ASSIGN.match(code) if "=" in code and (clock_candidate or samples or durations) else None
        if assignment:
            name, expression = assignment.groups()
            is_duration = duration(expression, samples, durations)
            samples.discard(name)
            durations.discard(name)
            # A clock shifted by a literal is usually a timestamp fixture, not a duration.
            read = CLOCK_READ.match(expression)
            shifted_timestamp = read and re.match(r"\s*\)\s*[-+]\s*\d", expression[read.end():])
            if is_duration and not (shifted_timestamp or expression.startswith("new Date(")):
                durations.add(name)
            elif read:
                samples.add(name)

        if exemption and exemption[1]:
            continue
        if has_clocks and ("expect" in code or "assert" in code):
            if assertion := ASSERT.search(code):
                candidate = assert_text(lines, index)[0][assertion.start():]
                if BOUND.search(candidate) and duration(candidate, samples, durations):
                    matches.append(Match(index + 1, "elapsed-bound", raw.strip()))

        if has_negative_waits and PYTHON_NEGATIVE_WAIT.search(code):
            matches.append(Match(index + 1, "timed-negative", raw.strip()))
        possible_wait = "sleep" in code if python else "await" in code or "Promise.race" in code
        if not sleep or not possible_wait:
            continue
        # A polling interval is not a fixed wait for an assertion to become true.
        if POLL.match(code):
            continue
        window = code
        wait = sleep.search(code)
        if (wait and not code[wait.end():].strip()) or (not wait and not python and AWAIT_PROMISE.search(code)):
            window = " ".join(row[1] for row in lines[index:index + 4]).split(";", 1)[0]
            wait = sleep.search(window)
        if wait and window[wait.end():].strip() and not ZERO.match(window, wait.end()):
            result, _ = assertion_after(lines, index, same_line_offset=wait.end())
            if result:
                kind = "timed-negative" if NEGATIVE.search(result) else "sleep-before-assert"
                matches.append(Match(index + 1, kind, raw.strip()))
        elif race_timer and (start := RACE.search(code)):
            race = " ".join(row[1] for row in lines[index:index + 4])[start.end():].split("]", 1)[0]
            if (wait := race_timer.search(race)) and not ZERO.match(race, wait.end()):
                result, raw_assertion = assertion_after(lines, index)
                # The timer can prove absence only if expiry is an expected result, not a test failure.
                if "reject" not in race and not re.search(r"\bthrow\b", race) and (
                    NEGATIVE.search(result) or TIMEOUT_SENTINEL.search(raw_assertion)
                ):
                    matches.append(Match(index + 1, "timed-negative", raw.strip()))
    return matches, errors


def load_allowlist(root):
    entries = json.loads((root / ALLOWLIST).read_text(encoding="utf-8"))
    if not isinstance(entries, dict):
        raise ValueError(f"{ALLOWLIST}: expected an object keyed by test path")
    for path, entry in entries.items():
        if not isinstance(entry, dict):
            raise ValueError(f"{ALLOWLIST}: {path}: expected counts and a one-line reason")
        reason = entry.get("reason")
        if not isinstance(reason, str) or not reason.strip() or len(reason.splitlines()) != 1:
            raise ValueError(f"{ALLOWLIST}: {path}: expected a nonempty one-line reason")
        counts = {kind: count for kind, count in entry.items() if kind != "reason"}
        if not counts or any(
            kind not in ADVICE or type(count) is not int or count < 1 for kind, count in counts.items()
        ):
            raise ValueError(f"{ALLOWLIST}: {path}: expected positive counts of known pattern kinds")
    return entries


def check(root):
    allowlist = load_allowlist(root)
    paths = list(test_paths(root))
    failures = 0
    accepted = 0
    for path in sorted(allowlist.keys() - set(paths)):
        print(f"{ALLOWLIST}: {path}: no such scanned test file; remove the stale entry.", file=sys.stderr)
        failures += 1
    for path in paths:
        text = (root / path).read_text(encoding="utf-8")
        matches, errors = scan(text, python=path.endswith(".py"))
        for line in errors:
            print(f"{path}:{line}: timing-ok requires a reason explaining why real time cannot "
                  "decide the result or why the test needs a real host.", file=sys.stderr)
        failures += len(errors)
        by_kind = defaultdict(list)
        for match in matches:
            by_kind[match.kind].append(match)
        for kind in ADVICE:
            expected = allowlist.get(path, {}).get(kind, 0)
            hits = by_kind[kind]
            if len(hits) == expected:
                accepted += expected
            elif len(hits) < expected:
                print(f"{path}: {kind}: found {len(hits)}, allowlisted {expected}; "
                      f"lower or remove the count in {ALLOWLIST}.", file=sys.stderr)
                failures += 1
            else:
                print(f"{path}: {kind}: found {len(hits)}, allowlisted {expected}.", file=sys.stderr)
                # Counts alone cannot identify which matching line was added.
                for hit in hits:
                    print(f"{path}:{hit.line}: {hit.text}", file=sys.stderr)
                marker = "#" if path.endswith(".py") else "//"
                print(f"  A test that depends on real elapsed time can fail on a busy runner. {ADVICE[kind]} "
                      f"For a justified exception, add a trailing `{marker} timing-ok: <reason>` comment, "
                      f"or update {ALLOWLIST} with the count and a one-line reason.", file=sys.stderr)
                failures += 1
    if not failures:
        print(f"PASS: test timing checked {len(paths)} files ({accepted} matches in {len(allowlist)} allowlisted files)")
    return int(bool(failures))


if __name__ == "__main__":
    try:
        sys.exit(check(ROOT))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"test timing: {error}")
