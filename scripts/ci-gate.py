#!/usr/bin/env python3
"""Verify release workflows or wait for CI on one exact commit."""

import argparse
import json
import os
import re
import subprocess
import sys
import time

REPOSITORY = "cortexkit/magic-context"
GH_TIMEOUT = 60
READ_RETRY_SECONDS = 15
MAX_READ_RETRY_SECONDS = 60
HTTP_CLIENT_RETRIES = 3
UNDETERMINED_EXIT = 3  # argparse already uses 2 for usage errors.

# gh --include prints a header block after each slurp delimiter.
HTTP_HEADERS = re.compile(r"(?m)(?:^|(?<=[\[,]))HTTP/\d(?:\.\d)? +([1-5]\d\d)\b[^\r\n]*\r?\n"
                          r"((?:[^\r\n]+\r?\n)*)\r?\n")
# GitHub answers 502 for one large page of a run's job list once the run has a rerun
# (observed 6 Dec 2026: 79 job records failed at 80 and 100 per page, passed at 60).
# `--paginate` follows the pages, so a smaller page costs one extra request.
JOBS_PAGE_SIZE = 50
WAIT_ITEM_TYPES = {
    "workflow_runs": {"id": (int,), "head_sha": (str,), "name": (str,), "head_branch": (str, type(None)),
                      "event": (str,), "status": (str,), "conclusion": (str, type(None))},
    "jobs": {"name": (str,), "status": (str,), "conclusion": (str, type(None))},
}
NATIVE_WORKFLOW_FILES = {
    "CI (macOS native)": ".github/workflows/ci-macos-native.yml",
    "CI (Windows Rust)": ".github/workflows/ci-rust-windows.yml",
}
CK_MC_REQUIRED_JOBS = {
    "CI": ("CI (required)", "Rust (mc-module integration)",
           *(f"Rust (mc-module lib {shard}/4)" for shard in range(1, 5)),
           "Rust (mc-module native Linux arm64)"),
    "CI (macOS native)": ("Rust (mc-module native macOS arm64)", "Rust (mc-module native macOS x64)"),
    "Smoke": ("opencode HTTP probe (127.0.0.1)", "opencode HTTP probe (0.0.0.0)"),
}


class Undetermined(RuntimeError):
    pass


class GitHubReadError(RuntimeError):
    def __init__(self, message, *, bounded=False):
        super().__init__(message)
        self.bounded = bounded


def gh_read_error(key, error):
    stdout, stderr = error.stdout or "", error.stderr or ""
    responses = list(HTTP_HEADERS.finditer(stdout))
    last = responses[-1] if responses else None
    if last and int(last[1]) >= 400:
        status, headers, body = int(last[1]), last[2], stdout[last.end():]
    else:
        # A transport error can follow successfully read pages of an inventory.
        code = re.search(r"\bHTTP\s+([45]\d\d)\b", stderr)
        status, headers, body = int(code[1]) if code else 0, "", "" if last else stdout
    rate_limited = status == 429 or (status == 403 and (
        re.search(r"(?im)^(?:x-ratelimit-remaining:[ \t]*0[ \t]*\r?$|retry-after:[ \t]*\S)", headers)
        or re.search(r"rate limit", stderr + body, re.IGNORECASE)))
    label = f"HTTP {status}" if status else f"gh exit {error.returncode}"
    detail = " ".join((stderr + " " + body).split())
    return GitHubReadError(f"{key}: {label}" + (f": {detail}" if detail else ""),
                           bounded=400 <= status < 500 and not rate_limited)


def jobs_route(run_id):
    return f"actions/runs/{int(run_id)}/jobs?filter=latest&per_page={JOBS_PAGE_SIZE}"


def inventory(route, key, *, deadline=None):
    command = ["gh", "api", "--paginate", "--slurp"]
    timeout = GH_TIMEOUT
    if deadline is not None:
        timeout = min(timeout, deadline - time.monotonic())
        if timeout <= 0:
            raise GitHubReadError(f"{key}: no time left for a GitHub read")
        # A 403 without the rate-limit headers is a permission error, not throttling.
        command.append("--include")
    try:
        result = subprocess.run([*command, f"repos/{REPOSITORY}/{route}"],
                                check=True, capture_output=True, text=True, timeout=timeout)
    except subprocess.CalledProcessError as error:
        if deadline is None:
            raise
        raise gh_read_error(key, error) from error
    except (subprocess.TimeoutExpired, UnicodeDecodeError) as error:
        if deadline is None:
            raise
        raise GitHubReadError(f"{key}: {error}") from error
    except OSError as error:
        if deadline is None:
            raise
        raise Undetermined(f"could not determine the result: {error}") from error
    try:
        pages = json.loads(HTTP_HEADERS.sub("", result.stdout) if deadline is not None else result.stdout)
    except json.JSONDecodeError as error:
        raise GitHubReadError(f"Invalid GitHub JSON for {key}: {error}") from error
    if not isinstance(pages, list) or not pages or any(
            not isinstance(page, dict) or not isinstance(page.get(key), list) for page in pages):
        raise GitHubReadError(f"Invalid GitHub response for {key}: expected a paginated {key} list")
    items = [item for page in pages for item in page[key]]
    if deadline is not None and any(not isinstance(item, dict) or any(
            field not in item or type(item[field]) not in types for field, types in WAIT_ITEM_TYPES[key].items())
            for item in items):
        raise GitHubReadError(f"Invalid GitHub response for {key}: unexpected item fields")
    return items


def slow_required(run):
    return run.get("event") == "schedule" or str(run.get("head_branch", "")).startswith("train/check-")


def push_branches(source, path):
    # These workflows use an inline list of literal branches and /** prefixes.
    # Refuse other trigger syntax rather than accidentally treating it as optional.
    source = re.sub(r"(?m)^ *#.*\n", "", source) + "\n"
    triggers = re.search(r"(?m)^on:\n((?: +[^\n]*\n|\n)*)", source)
    push = re.search(r"(?m)^  push:\n((?: {4}[^\n]*\n|\n)*)", triggers[1]) if triggers else None
    branches = re.fullmatch(r"    branches: *\[(.*)\] *", push[1].strip("\n")) if push else None
    if not branches:
        raise RuntimeError(f"Unsupported push filters in {path}; expected an inline branches list")
    for item in branches[1].split(","):
        pattern = item.strip()
        if pattern and pattern[0] in "\"'" and pattern[-1] == pattern[0]:
            pattern = pattern[1:-1]
        if not re.fullmatch(r"[A-Za-z0-9._/-]+(?:/\*\*)?", pattern):
            raise RuntimeError(f"Unsupported push branch pattern {item.strip()!r} in {path}")
        yield pattern


def native_workflows_for_branch(sha, branch):
    # Inspect the candidate tree, not the current checkout or what GitHub has
    # happened to index so far. The 0.49 line predates both workflows.
    paths = subprocess.run(["git", "ls-tree", "--full-tree", "--name-only", sha, "--",
                            *NATIVE_WORKFLOW_FILES.values()],
                           check=True, capture_output=True, text=True, timeout=GH_TIMEOUT).stdout.splitlines()
    required = []
    for workflow, path in NATIVE_WORKFLOW_FILES.items():
        if path not in paths:
            continue
        source = subprocess.run(["git", "show", f"{sha}:{path}"], check=True, capture_output=True,
                                text=True, timeout=GH_TIMEOUT).stdout
        patterns = tuple(push_branches(source, path))
        if any(branch == pattern or (pattern.endswith("/**") and branch.startswith(pattern[:-2]))
               for pattern in patterns):
            required.append(workflow)
    return required


def workflow_runs(sha, *, deadline=None):
    return inventory(f"actions/runs?head_sha={sha}&per_page=100", "workflow_runs", deadline=deadline)


def matching_runs(runs, sha, name, branch=None):
    names = {name}
    if name == "Smoke":
        names.add("Smoke (opencode bring-up on Linux)")
    return [run for run in runs if run.get("head_sha") == sha and run.get("name") in names
            and (branch is None or (run.get("head_branch") == branch and run.get("event") == "push"))]


def latest_run(runs, sha, name, branch):
    matches = matching_runs(runs, sha, name, branch)
    # Waiting for a branch push follows its newest run, not older evidence.
    return max(matches, key=lambda run: int(run["id"])) if matches else None


# GitHub's head_sha run list can briefly omit runs that have just finished, so
# a missing run is looked up again a few times before the release is refused.
# A run that is present but unfinished, failed or cancelled is never retried.
MISSING_RUN_RETRIES = 4
MISSING_RUN_RETRY_SECONDS = 15


def missing_run_retry_seconds():
    # Only the offline release-script tests set this, so a missing-run case
    # does not spend a minute sleeping.
    return float(os.environ.get("CI_GATE_MISSING_RUN_RETRY_SECONDS", MISSING_RUN_RETRY_SECONDS))


def verify_slow_jobs(jobs):
    required = {f"Slow unit ({mode})" for mode in ("normal", "assertions")}
    successful = {job.get("name") for job in jobs
                  if job.get("status") == "completed" and job.get("conclusion") == "success"}
    missing = required - successful
    if missing:
        raise RuntimeError(f"required slow lane did not succeed: {', '.join(sorted(missing))}")


def verify_release(sha, sleep=time.sleep):
    delay = missing_run_retry_seconds()
    runs = workflow_runs(sha)

    def find_with_retry(name):
        nonlocal runs
        matches = matching_runs(runs, sha, name)
        for attempt in range(MISSING_RUN_RETRIES):
            if matches:
                break
            print(f"{name} for {sha}: missing, looking again in {delay:g}s "
                  f"(retry {attempt + 1}/{MISSING_RUN_RETRIES})", flush=True)
            sleep(delay)
            runs = workflow_runs(sha)
            matches = matching_runs(runs, sha, name)
        return matches

    successful_ci = []
    for name in ("CI", "Smoke"):
        matches = find_with_retry(name)
        completed = [run for run in matches if run.get("status") == "completed"]
        failed = [run for run in completed
                  if run.get("conclusion") not in ("success", "cancelled", "neutral", "skipped")]
        if failed:
            run = max(failed, key=lambda run: int(run["id"]))
            raise RuntimeError(f"{name} for {sha}: completed/{run.get('conclusion')}, "
                               f"not completed/success (run {run['id']})")
        successful = [run for run in completed if run.get("conclusion") == "success"]
        if not successful:
            run = max(matches, key=lambda run: int(run["id"])) if matches else None
            state = f"{run.get('status')}/{run.get('conclusion')}" if run else "missing"
            raise RuntimeError(f"{name} for {sha}: {state}, not completed/success")
        # Unfinished or cancelled reruns do not invalidate completed successes.
        run = max(successful, key=lambda run: int(run["id"]))
        print(f"{name}: completed/success for {sha} (run {run['id']})", flush=True)
        if name == "CI":
            successful_ci = successful
    # A later fast master run must not erase the exact candidate's slow evidence.
    slow = max((run for run in successful_ci if slow_required(run)),
               key=lambda run: int(run["id"]), default=None)
    if not slow:
        raise RuntimeError(f"CI slow lane for {sha}: no completed/success nightly or train/check-* run")
    verify_slow_jobs(inventory(jobs_route(slow["id"]), "jobs"))
    print(f"Slow unit: completed/success for {sha} (run {slow['id']})", flush=True)
    branch = slow.get("head_branch")
    if not branch:
        raise RuntimeError(f"CI slow lane for {sha}: run {slow['id']} has no branch")
    native = native_workflows_for_branch(sha, branch)
    if native:
        verify_native_release(sha, branch, native, runs, sleep, delay)


def verify_native_release(sha, branch, workflows, runs, sleep, delay):
    for attempt in range(MISSING_RUN_RETRIES + 1):
        missing, finished = [], {}
        for name in workflows:
            run = latest_run(runs, sha, name, branch)
            if run is None:
                missing.append(name)
            elif require_success_if_completed(name, run, sha):
                finished[name] = run
            else:
                raise RuntimeError(f"{name} push for {sha} on {branch}: {run['status']}, not completed/success")
        if not missing:
            for name, run in finished.items():
                print(f"{name}: completed/success for {sha} (run {run['id']})", flush=True)
            return
        if attempt == MISSING_RUN_RETRIES:
            raise RuntimeError(f"{', '.join(missing)} push for {sha} on {branch}: missing, not completed/success")
        print(f"{', '.join(missing)} for {sha}: missing, looking again in {delay:g}s "
              f"(retry {attempt + 1}/{MISSING_RUN_RETRIES})", flush=True)
        sleep(delay)
        runs = workflow_runs(sha)


def verify_ck_mc_jobs(workflow, run, jobs):
    for name in CK_MC_REQUIRED_JOBS[workflow]:
        outcomes = [(job.get("status"), job.get("conclusion")) for job in jobs if job.get("name") == name]
        if outcomes != [("completed", "success")]:
            raise RuntimeError(f"{workflow} job {name}: expected one completed/success, "
                               f"got {outcomes} (run {run['id']}, {run['head_sha']})")


def verify_ck_mc(sha, branch):
    runs = workflow_runs(sha)
    for workflow in NATIVE_WORKFLOW_FILES:
        run = latest_run(runs, sha, workflow, branch)
        if run is None or not require_success_if_completed(workflow, run, sha):
            raise RuntimeError(f"{workflow} push for {sha} on {branch} is missing or not completed")
        if workflow not in CK_MC_REQUIRED_JOBS:
            print(f"{workflow}: completed/success for {sha} (run {run['id']})", flush=True)
    for workflow in CK_MC_REQUIRED_JOBS:
        run = latest_run(runs, sha, workflow, branch)
        if run is None or run.get("status") != "completed":
            raise RuntimeError(f"{workflow} push for {sha} on {branch} is missing or not completed")
        verify_ck_mc_jobs(workflow, run, inventory(jobs_route(run["id"]), "jobs"))
        print(f"{workflow}: required release jobs succeeded for {sha} (run {run['id']})", flush=True)


def require_success_if_completed(workflow, run, sha):
    if run is None or run.get("status") != "completed":
        return False
    if run.get("conclusion") != "success":
        raise RuntimeError(f"{workflow} run {run['id']}: {run.get('conclusion')} ({sha})")
    return True


def wait_ci(sha, branch, timeout, interval, workflow="CI"):
    deadline = time.monotonic() + timeout
    native = native_workflows_for_branch(sha, branch) if workflow == "CI" else []
    pending = [workflow, *native]
    checked_attempt = None
    retry_delay = READ_RETRY_SECONDS
    client_errors = 0
    last_error = None
    while time.monotonic() < deadline:
        try:
            runs = workflow_runs(sha, deadline=deadline)
            run = latest_run(runs, sha, workflow, branch)
            finished = {}
            for name in native:
                candidate = latest_run(runs, sha, name, branch)
                if candidate is not None and require_success_if_completed(name, candidate, sha):
                    finished[name] = candidate
            jobs = []
            attempt = (run["id"], run["run_attempt"]) if run and "run_attempt" in run else None
            if run and (attempt is None or checked_attempt != attempt or run["status"] != "completed"):
                checked_attempt = None
                jobs = inventory(jobs_route(run["id"]), "jobs", deadline=deadline)
        except GitHubReadError as error:
            last_error = error
            client_errors += error.bounded
            if client_errors > HTTP_CLIENT_RETRIES:
                raise Undetermined(f"{workflow} for {sha}: could not determine the result after "
                                   f"{client_errors} GitHub client errors; last read: {error}") from error
            delay = max(interval, retry_delay)
            remaining = deadline - time.monotonic()
            if delay >= remaining:
                if remaining > 0:
                    time.sleep(remaining)
                break
            print(f"ci-gate: {error}; retrying in {delay:g}s", file=sys.stderr, flush=True)
            time.sleep(delay)
            retry_delay = min(retry_delay * 2, MAX_READ_RETRY_SECONDS)
            # A rerun may have started during the outage. Refresh the run before reading its jobs.
            continue
        last_error = None
        retry_delay = READ_RETRY_SECONDS
        client_errors = 0
        if run:
            for job in jobs:
                if job.get("conclusion") not in (None, "success", "skipped", "neutral"):
                    raise RuntimeError(f"{workflow} job {job['name']}: {job['conclusion']} (run {run['id']}, {sha})")
            if require_success_if_completed(workflow, run, sha):
                if attempt is None or checked_attempt != attempt:
                    if workflow == "Smoke":
                        verify_ck_mc_jobs(workflow, run, jobs)
                    elif branch.startswith("train/check-"):
                        verify_slow_jobs(jobs)
                    # Completed jobs do not need another API read unless the
                    # run is retried while a standalone workflow is pending.
                    checked_attempt = attempt
                finished[workflow] = run
        pending = [name for name in (workflow, *native) if name not in finished]
        if not pending:
            for name in (workflow, *native):
                print(f"{name}: completed/success for {sha} (run {finished[name]['id']})", flush=True)
            return
        time.sleep(min(interval, max(0, deadline - time.monotonic())))
    detail = f"; last GitHub read: {last_error}" if last_error else ""
    raise Undetermined(f"{', '.join(pending)} for {sha}: could not determine the result "
                       f"(timed out after {timeout:g}s){detail}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("release", "wait", "wait-smoke", "verify-ck-mc"))
    parser.add_argument("sha")
    parser.add_argument("--branch")
    parser.add_argument("--timeout", type=float, default=7200)
    parser.add_argument("--interval", type=float, default=60)
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9a-f]{40}", args.sha):
        parser.error("Expected a full commit SHA")
    if args.timeout <= 0 or args.interval <= 0:
        parser.error("Timeout and interval must be positive")
    if args.mode == "release":
        verify_release(args.sha)
    else:
        if not args.branch:
            parser.error(f"{args.mode} requires --branch")
        if args.mode == "verify-ck-mc":
            verify_ck_mc(args.sha, args.branch)
        else:
            wait_ci(args.sha, args.branch, args.timeout, args.interval,
                    workflow="Smoke" if args.mode == "wait-smoke" else "CI")


if __name__ == "__main__":
    try:
        main()
    except Undetermined as error:
        print(f"ci-gate: {error}", file=sys.stderr)
        sys.exit(UNDETERMINED_EXIT)
    except (RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        sys.exit(f"ci-gate: {error}")
