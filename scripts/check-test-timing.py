#!/usr/bin/env python3
"""Ratchet down tests whose assertions depend on a real clock."""

from bisect import bisect_right
from collections import defaultdict
from dataclasses import dataclass
import json
from pathlib import Path
from posixpath import normpath
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parent.parent
ALLOWLIST = "scripts/test-timing-allowlist.json"
SCOPES = ("packages/plugin", "packages/pi-plugin", "packages/cli", "packages/e2e-tests", "scripts", "crates")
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
        parts = path.split("/")
        rust_source = (len(parts) >= 4 and parts[0] == "crates" and parts[2] in {"src", "tests"}
                       and path.endswith(".rs"))
        if (is_test or rust_source) and (root / path).is_file():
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


RUST_TOKEN = re.compile(
    r'''//|/\*|"|\b(?:br|cr|r)(?P<hashes>#*)"|'''
    r"'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|[^\n])|[^'\\\n])'"
)
RUST_BLOCK_COMMENT = re.compile(r"/\*|\*/")
RUST_STRING_END = re.compile(r'\\[\s\S]|(")')
RUST_ITEM = re.compile(
    r"(?P<attrs>(?:\#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+|unsafe\s+|const\s+)*"
    r"\b(?:(?P<module>mod\s+\w+\s*\{)|fn\s+\w+\s*(?:<[^{}]*?>\s*)?\()"
)
RUST_BODY = re.compile(r"[;{]")
RUST_CFG_TEST = re.compile(r"#\[\s*cfg\s*\(\s*(?:test\s*\)|all\s*\(\s*test\s*[,)]\s*)")
RUST_MODULE_LINK = re.compile(r"^[ \t]*((?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s*)?mod\s+(\w+)\s*;", re.M)
RUST_PATH = re.compile(r'#\[\s*path\s*=\s*"([^"\n]+)"\s*\]')
RUST_TEST = re.compile(r"#\[\s*(?:tokio::)?test\s*[\](]")
RUST_PAUSED = re.compile(r"\btokio::test\s*\([^)]*\bstart_paused\s*=\s*true\b")
RUST_IMPORT = re.compile(r"\buse\s+(tokio::time|std::time|std::thread)::(\{[^{}]+\}|\w+(?:\s+as\s+\w+)?)\s*;")
RUST_LET = r"\blet\s+(?:mut\s+)?(?P<name>\w+)\s*(?::\s*[\w:<>]+\s*)?=(?!=|>)"
RUST_ASSERT = r"\bassert(?:_eq|_ne|_matches)?\s*!\s*\("
RUST_COMPARE = re.compile(r"(?<![=<>-])(?:[<>]=?|==|!=)(?![=<>])")
RUST_ELAPSED = r"\s*\.\s*(?:elapsed|(?:checked_|saturating_)?duration_since)\s*\("
RUST_ABSENT = r"\.\s*(?:is_err|is_none|unwrap_err|expect_err)\s*\("
RUST_UNWRAP_ERR = re.compile(r"\.\s*(?:unwrap_err|expect_err)\s*\(")
RUST_OPTION = r"(?:\.\s*ok\s*\(\s*\)\s*)?"
RUST_IS_OK = r"\.\s*is_ok\s*\(\s*\)"
RUST_ERR_PATTERN = re.compile(r"\bErr\s*\(\s*(?:_|\w+(?:::\w+)*)\s*\)")
RUST_MATCH_ARM = re.compile(r"\b(Ok|Err)\s*\([^()]*\)\s*=>")
RUST_ABORT = re.compile(r"\b(?:panic|unreachable)\s*!")
RUST_ZERO_SLEEP = re.compile(r"\s*(?:[\w:]*Duration::ZERO|[\w:]*Duration::from_\w+\(\s*0\s*\))\s*$")
RUST_PENDING = re.compile(r"\s*(?:std::future::)?pending(?:::<[^>]+>)?\(\s*\)\s*,?\s*$")
RUST_POLL_BLOCK = re.compile(r"\bwhile\s+![^{}]+$")
RUST_PAUSED_RUNTIME = re.compile(r"\btokio::runtime::Builder::new_current_thread\s*\(\s*\)[\s\S]*"
                                 r"\.\s*start_paused\s*\(\s*true\s*\)")


def rust_source(text):
    """Mask Rust literals and comments without shifting source positions."""
    code = []
    comments = {}
    offset = 0
    while token := RUST_TOKEN.search(text, offset):
        code.append(text[offset:token.start()])
        offset = token.end()
        if token[0] == "//":
            end = text.find("\n", offset)
            offset = end if end >= 0 else len(text)
            comments[token.start()] = text[token.end():offset]
        elif token[0] == "/*":
            depth = 1
            while depth and (mark := RUST_BLOCK_COMMENT.search(text, offset)):
                depth += 1 if mark[0] == "/*" else -1
                offset = mark.end()
            if depth:
                offset = len(text)
        elif token[0] == '"':
            while mark := RUST_STRING_END.search(text, offset):
                offset = mark.end()
                if mark[1]:
                    break
            else:
                offset = len(text)
        elif token["hashes"] is not None:
            end = text.find('"' + token["hashes"], offset)
            offset = end + 1 + len(token["hashes"]) if end >= 0 else len(text)
        code.append(re.sub(r"[^\n]", " ", text[token.start():offset]))
    code.append(text[offset:])
    return "".join(code), comments


def rust_delimiters(code):
    ends, stack = {}, []
    for token in re.finditer(r"[(){}\[\]]", code):
        if token[0] in "({[":
            stack.append(token)
        elif stack and "({["[")}]".index(token[0])] == stack[-1][0]:
            ends[stack.pop().start()] = token.start()
    return ends


def rust_split_at(code, ends, start, stop, marker):
    """Find a statement or argument boundary, skipping nested expressions."""
    while start < stop:
        if code[start] == marker:
            return start
        start = ends.get(start, start) + 1
    return stop


def rust_functions(code, ends, whole_file):
    test_modules = []
    for item in RUST_ITEM.finditer(code):
        start = item.end() - 1
        if start not in ends:
            continue
        attrs = item["attrs"]
        if item["module"]:
            if RUST_CFG_TEST.search(attrs):
                test_modules.append((start, ends[start]))
            continue
        is_test = bool(RUST_TEST.search(attrs))
        if not (whole_file or is_test or
                any(lo < start < hi for lo, hi in test_modules)):
            continue
        body = RUST_BODY.search(code, ends[start] + 1)
        if body and body[0] == "{":
            body_start = body.start()
            if body_start in ends:
                yield body_start, ends[body_start], bool(RUST_PAUSED.search(attrs)), is_test


def rust_patterns(code):
    paths = {"sleep": {"std::thread::sleep", "tokio::time::sleep"}, "timeout": {"tokio::time::timeout"},
             "pause": {"tokio::time::pause"}, "resume": {"tokio::time::resume"},
             "clock": {"Instant", "SystemTime", "std::time::Instant", "std::time::SystemTime", "tokio::time::Instant"}}
    tokio = {"tokio::time::sleep", "tokio::time::timeout", "tokio::time::Instant"}
    has_std_instant = False
    for namespace, names in RUST_IMPORT.findall(code):
        for name in names.strip("{}").split(","):
            name, _, alias = name.strip().partition(" as ")
            if namespace == "std::time" and (alias or name) == "Instant":
                has_std_instant = True
            for kind, known in paths.items():
                for path in tuple(known):
                    if path == f"{namespace}::{name}" or (name == "self" and path.startswith(namespace + "::")):
                        local = (alias or name) if name != "self" else (
                            (alias or namespace.split("::")[-1]) + path[len(namespace):]
                        )
                        known.add(local)
                        if path in tokio:
                            tokio.add(local)
    if not has_std_instant:
        # A test module can inherit Tokio's Instant through `use super::*`.
        tokio.add("Instant")

    def alternatives(kind):
        return r"(?<![\w:.])(?:" + "|".join(map(re.escape, sorted(paths[kind]))) + r")"

    events = re.compile(
        rf"(?P<sleep>{alternatives('sleep')})\s*\(|(?P<timeout>{alternatives('timeout')}|\.recv_timeout)\s*\("
        rf"|(?P<pause>{alternatives('pause')})\s*\(\s*\)|(?P<resume>{alternatives('resume')})\s*\(\s*\)"
        rf"|(?P<assertion>{RUST_ASSERT})"
        rf"|(?P<binding>{RUST_LET})|(?P<runtime>\b\w+\.block_on\s*\()|(?P<block>[{{}}])"
    )
    clock = re.compile(rf"(?P<clock>{alternatives('clock')})::now\s*\(\s*\)")
    return events, clock, tokio


def rust_clock_value(expression, clock, tokio, paused, samples, durations):
    live_samples = {name for name, simulated in samples.items() if not (simulated and paused)}
    expression = expression.lstrip(" (.&\t\n")

    def sample_tail(value):
        if read := clock.match(value):
            return value[read.end():], read["clock"] in tokio
        if (name := re.match(r"\w+", value)) and name[0] in live_samples:
            return value[name.end():], False
        return None, False

    if (name := re.match(r"\w+", expression)) and name[0] in durations:
        return "duration"
    tail, simulated = sample_tail(expression)
    if tail is not None:
        if not tail.strip() and clock.match(expression):
            return "tokio" if simulated else "real"
        if simulated and paused:
            return None
        if (elapsed := re.match(RUST_ELAPSED, tail)) and (
            "since" not in elapsed[0] or sample_tail(tail[elapsed.end():].lstrip())[0] is not None
        ):
            return "duration"
        if tail.lstrip().startswith("-") and sample_tail(tail.lstrip()[1:].lstrip())[0] is not None:
            return "duration"
    return None


def rust_elapsed_assertion(event, condition, clock_value):
    if event[0].startswith(("assert_eq", "assert_ne")):
        return any(clock_value(arg) == "duration" for arg in condition.split(",", 1))
    # Check the measured value in the compared expression, not a message argument or a separate predicate.
    return any(any(clock_value(side) == "duration" for side in RUST_COMPARE.split(clause, 1))
               for clause in re.split(r"&&|\|\|", condition) if RUST_COMPARE.search(clause))


def rust_negative(condition, result, outcome):
    value = rf"(?<![\w.]){re.escape(result)}\b\s*"
    if outcome == "ok":
        return re.search(r"!\s*" + value + r"(?!\s*\.)", condition)
    if outcome == "err":
        return re.fullmatch(value + r"(?:,\s*true)?", condition.strip())
    negated = r"(?<!\w)!\s*\(*\s*(?:matches\s*!\s*\(\s*)?" + value + r"(?:" + RUST_OPTION + RUST_ABSENT + r"|,)"
    if re.search(negated, condition) or re.search(r"(?:,|==)\s*false\s*$", condition):
        return False
    return (re.search(value + RUST_OPTION + RUST_ABSENT, condition)
            or re.search(r"!\s*" + value + RUST_IS_OK, condition)
            or re.search(value + r",\s*" + RUST_ERR_PATTERN.pattern, condition))


def rust_match_expects_expiry(code, ends, start):
    # A match that explicitly fails on success and accepts Err uses expiry as evidence.
    arms = {}
    cursor, stop = start + 1, ends.get(start, start)
    while cursor < stop:
        comma = rust_split_at(code, ends, cursor, stop, ",")
        arm = code[cursor:comma].strip()
        if not arm:
            break
        if not (pattern := RUST_MATCH_ARM.match(arm)):
            return False
        arms[pattern[1]] = bool(RUST_ABORT.search(arm, pattern.end()))
        cursor = comma + 1
    return arms == {"Ok": True, "Err": False}


def rust_function_matches(code, ends, events, clock, tokio, start, stop, starts_paused, is_test, line_at):
    samples, durations, pending = {}, set(), {}
    sleeps = defaultdict(list)
    block, binding, assertion = start, None, None
    blocks, paused_runtimes, paused_until = [], set(), 0
    clock_override = None
    polling = set()

    def clock_value(expression):
        return rust_clock_value(expression, clock, tokio, paused, samples, durations)

    for event in events.finditer(code, start + 1, stop):
        index, end = event.span()
        paused = (starts_paused or index < paused_until) if clock_override is None else clock_override
        if event["block"]:
            if event[0] == "{":
                blocks.append((block, clock_override))
                block = index
                # Polling until a readiness predicate is true uses the clock as a hang guard.
                previous = code[max(start, index - 200):index].rsplit(";", 1)[-1]
                if RUST_POLL_BLOCK.search(previous) and "sleep" in code[index:ends.get(index, index)]:
                    polling.add(block)
            elif blocks:
                sleeps.pop(block, None)
                block, clock_override = blocks.pop()
            continue
        if event["pause"] or event["resume"]:
            # A conditional or spawned task can change the clock locally, but need not have run after its block ends.
            clock_override = bool(event["pause"])
            continue
        if event["runtime"]:
            if event[0].split(".", 1)[0] in paused_runtimes:
                paused_until = ends.get(end - 1, 0)
            continue
        if event["binding"]:
            name = event["name"]
            last = rust_split_at(code, ends, end, stop, ";")
            expression = code[end:last]
            value = clock_value(expression)
            paused_runtimes.discard(name)
            if RUST_PAUSED_RUNTIME.search(expression):
                paused_runtimes.add(name)
            durations.discard(name)
            samples.pop(name, None)
            pending.pop(name, None)
            if value == "duration":
                durations.add(name)
            elif value:
                samples[name] = value == "tokio"
            binding = name, end, last
            continue
        if event["assertion"]:
            last = ends.get(end - 1, end)
            if event[0].startswith(("assert_eq", "assert_ne", "assert_matches")):
                comma = rust_split_at(code, ends, end, last, ",")
                last = rust_split_at(code, ends, comma + 1, last, ",")
            else:
                last = rust_split_at(code, ends, end, last, ",")
            assertion = end, last
            condition = code[end:last]
            if not (block in polling and "<" in condition) and rust_elapsed_assertion(event, condition, clock_value):
                yield index, "elapsed-bound"
            for name, (wait, outcome) in pending.items():
                if rust_negative(condition, name, outcome):
                    yield wait, "timed-negative"
            for wait, wait_end in sleeps.pop(block, []):
                if line_at(index) - line_at(wait) <= NEARBY_LINES and not re.search(
                    r"\breturn\b|\.\s*(?:join|recv)\s*\(", code[wait_end:index]
                ):
                    yield wait, "sleep-before-assert"
            continue

        closing = ends.get(end - 1)
        if closing is None or (event.lastgroup != "timeout" and event.lastgroup != "sleep"):
            continue
        is_async = event[event.lastgroup] in tokio
        if is_async and paused:
            continue
        tail_start = closing + 1
        while tail_start < stop and code[tail_start].isspace():
            tail_start += 1
        if is_async:
            await_token = re.match(r"\.\s*await\b\s*", code[tail_start:stop])
            if not await_token:
                continue
            tail_start += await_token.end()
        tail = code[tail_start:stop]
        if event["sleep"]:
            if tail.startswith(";") and not RUST_ZERO_SLEEP.fullmatch(code[end:closing]):
                sleeps[block].append((index, closing + 1))
            continue

        # A timeout that fails the test on expiry is a watchdog, even before a negative assertion.
        if re.match(r"\.\s*(?:unwrap|unwrap_or_else|expect)\s*\(", tail):
            sleeps.pop(block, None)
            continue
        asserted = ""
        if assertion is not None and assertion[0] <= index < assertion[1]:
            before = code[assertion[0]:index]
            if event["timeout"] == ".recv_timeout":
                before = re.sub(r"\b\w+(?:\.\w+)*\s*$", "", before)
            asserted = before + "wait_result" + code[tail_start:assertion[1]]
        rejects_ready = RUST_UNWRAP_ERR.match(tail)
        if rejects_ready and is_async and not (is_test or asserted):
            future_arg = rust_split_at(code, ends, end, closing, ",") + 1
            if RUST_PENDING.fullmatch(code[future_arg:closing]):
                # An async helper that awaits a never-ready future under a timeout is
                # only a timer: its expiry says nothing about an operation not happening.
                continue
        if (rejects_ready or (asserted and rust_negative(asserted, "wait_result", "result"))
            or (tail.startswith("{") and rust_match_expects_expiry(code, ends, tail_start))):
            yield index, "timed-negative"
        elif binding and binding[1] <= index < binding[2] and closing < binding[2]:
            name = binding[0]
            if re.match(RUST_IS_OK, tail):
                pending[name] = index, "ok"
            elif re.match(RUST_OPTION + RUST_ABSENT, tail):
                pending[name] = index, "err"
            elif re.match(RUST_OPTION + r";", tail):
                pending[name] = index, "result"


def scan_rust(text, whole_file=False):
    if not any(token in text for token in ("::now", "sleep", "timeout", "timing-ok:")):
        return [], []
    code, comments = rust_source(text)
    ends = rust_delimiters(code)
    events, clock, tokio = rust_patterns(code)
    newlines = [m.start() for m in re.finditer("\n", text)]
    lines = text.splitlines()

    def line_at(pos):
        return bisect_right(newlines, pos)

    hits, errors, exemptions = set(), set(), set()
    for offset, comment in comments.items():
        if exemption := EXEMPTION.fullmatch(comment):
            line = line_at(offset)
            if code[newlines[line - 1] + 1 if line else 0:offset].strip():
                (exemptions if exemption[1] else errors).add(line)
    for start, stop, paused, is_test in rust_functions(code, ends, whole_file):
        for offset, kind in rust_function_matches(code, ends, events, clock, tokio, start, stop, paused, is_test, line_at):
            line = line_at(offset)
            if line not in exemptions:
                hits.add((line, kind))
    return [Match(line + 1, kind, lines[line].strip()) for line, kind in sorted(hits)], [line + 1 for line in sorted(errors)]


def rust_test_files(sources):
    # Follow out-of-line test modules as well as the usual test file names.
    # Only resolve names among the non-ignored paths already listed by Git.
    files = set()
    links = defaultdict(list)
    for path, text in sources.items():
        parts = path.parts
        if parts[2] == "tests" or any(
            part == "tests" or part.endswith("_tests") for part in (*parts[3:-1], path.stem)
        ):
            files.add(path)
        if parts[2] != "src":
            continue
        for module in RUST_MODULE_LINK.finditer(text):
            attrs, name = module.groups()
            if explicit := RUST_PATH.search(attrs):
                choices = (Path(normpath(path.parent / explicit[1])),)
            else:
                parent = path.parent if path.name in {"lib.rs", "main.rs", "mod.rs"} else path.with_suffix("")
                choices = (parent / (name + ".rs"), parent / name / "mod.rs")
            for candidate in choices:
                if candidate in sources:
                    links[path].append(candidate)
                    if RUST_CFG_TEST.search(attrs):
                        files.add(candidate)
    stack = list(files)
    while stack:
        for candidate in links[stack.pop()]:
            if candidate not in files:
                files.add(candidate)
                stack.append(candidate)
    return files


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
    rust_sources = {Path(path): (root / path).read_text(encoding="utf-8") for path in paths if path.endswith(".rs")}
    rust_tests = rust_test_files(rust_sources)
    failures = 0
    accepted = 0
    for path in sorted(allowlist.keys() - set(paths)):
        print(f"{ALLOWLIST}: {path}: no such scanned test file; remove the stale entry.", file=sys.stderr)
        failures += 1
    for path in paths:
        if path.endswith(".rs"):
            rust_path = Path(path)
            matches, errors = scan_rust(rust_sources[rust_path], rust_path in rust_tests)
        else:
            matches, errors = scan((root / path).read_text(encoding="utf-8"), python=path.endswith(".py"))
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
        print(f"PASS: test timing checked {len(paths)} files, including {len(rust_sources)} Rust sources "
              f"({accepted} matches in {len(allowlist)} allowlisted files)")
    return int(bool(failures))


if __name__ == "__main__":
    try:
        sys.exit(check(ROOT))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"test timing: {error}")
