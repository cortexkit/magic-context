#!/usr/bin/env python3
"""Wait for a CI artifact from this run, within the producer and total wait budgets."""

import argparse
import contextlib
import errno
import http.client
import io
import json
import os
import random
import socket
import sys
import time
import unittest
from datetime import datetime, timezone
from email.message import Message
from unittest.mock import patch
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from ci_artifact_rate_limit import QUEUE_ALLOWANCE_SECONDS, RateLimitBeyondCap, rate_limit, wait_out_rate_limit

ARTIFACT_PROPAGATION_GRACE_SECONDS = 60
# Pauses between retries of a transient API error; the last one repeats.
TRANSIENT_RETRY_DELAYS = (1, 2, 4, 8, 16, 30)
# Let the job-list retries reach their steady pacing and repeat it for about a
# minute before trusting an earlier attempt without job evidence.
JOB_LIST_OUTAGE_SECONDS = 120
RETRY_LOG_INTERVAL_SECONDS = 60
# GitHub can return HTTP 502 for larger job pages on reruns, including attempt-specific listings.
JOBS_PAGE_SIZE = 50


class JobListUnavailable(Exception):
    pass


def _timestamp(value, producer):
    if not value:
        return None
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except (TypeError, ValueError) as error:
        raise RuntimeError(f"{producer}: invalid timestamp {value!r}") from error
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed.timestamp()


def resolve_max_wait_seconds(producer_timeout, override=None):
    if override is None:
        return producer_timeout + QUEUE_ALLOWANCE_SECONDS
    if override < producer_timeout:
        raise ValueError("maximum wait override cannot be less than producer timeout")
    return override


def wait_for_artifact(
    fetch,
    producer,
    artifact,
    timeout,
    clock=time.monotonic,
    pause=time.sleep,
    max_wait=None,
    wall_clock=time.time,
    *,
    upload_step=None,
    uniform=random.uniform,
    total_deadline=None,
    current_name=None,
    select_artifacts=lambda items: items,
    select_outage_artifact=lambda items: None,
):
    max_wait = resolve_max_wait_seconds(timeout, max_wait)
    if total_deadline is None:
        total_deadline = clock() + max_wait
    success_missing_deadline = None
    producer_deadline = None
    next_jobs = clock() + (uniform(0, 10) if upload_step else 0)
    next_artifacts = next_jobs
    last_jobs = float("-inf")
    artifact_interval = None
    jobs_unavailable_since = None
    job_failures = 0
    outage_fallback = False

    def refresh_job():
        nonlocal last_jobs, next_jobs, next_artifacts, producer_deadline, success_missing_deadline
        nonlocal jobs_unavailable_since, job_failures, outage_fallback
        last_jobs = clock()
        try:
            matches = [job for job in fetch("jobs")["jobs"] if job["name"] == producer]
        except JobListUnavailable:
            now = clock()
            if jobs_unavailable_since is None:
                jobs_unavailable_since = now
            next_jobs = now + TRANSIENT_RETRY_DELAYS[min(job_failures, len(TRANSIENT_RETRY_DELAYS) - 1)]
            job_failures += 1
            outage_fallback = now - jobs_unavailable_since >= JOB_LIST_OUTAGE_SECONDS
            producer_deadline = success_missing_deadline = None
            return False, artifact_interval or (12, 15), None
        jobs_unavailable_since = None
        job_failures = 0
        outage_fallback = False
        if len(matches) > 1:
            raise RuntimeError(f"{producer}: ambiguous producer jobs")
        job = matches[0] if matches else None
        completed = job is not None and job["status"] == "completed"
        if job is not None and completed and job["conclusion"] != "success":
            return completed, None, job
        started = _timestamp(job.get("started_at"), producer) if job and job["status"] == "in_progress" else None
        producer_deadline = started + timeout if started is not None else None

        # After the first check, defer artifact polling while the upload is queued.
        step = next((step for step in (job or {}).get("steps", []) or []
                     if upload_step and step.get("name") == upload_step), None)
        if step and not completed and step.get("status") == "queued":
            next_artifacts = float("inf")
            next_jobs = last_jobs + uniform(27, 30)
            return completed, None, None
        else:
            if next_artifacts == float("inf"):
                next_artifacts = clock()
            # Once uploads can exist, only the artifact list needs frequent reads.
            next_jobs = last_jobs + uniform(60, 65)
            return completed, (5, 10) if step else (12, 15), None

    def check_total_deadline():
        if clock() >= total_deadline:
            raise RuntimeError(f"{producer}: artifact wait timed out after {max_wait:g}s total cap")

    def check_deadlines():
        if success_missing_deadline is not None and clock() >= success_missing_deadline:
            raise RuntimeError(f"{producer}: producer succeeded without artifact {artifact}")
        if producer_deadline is not None and wall_clock() >= producer_deadline:
            raise RuntimeError(f"{producer}: artifact wait timed out after {timeout:g}s since producer started")
        check_total_deadline()

    def deadlines(now):
        expires = min(total_deadline, success_missing_deadline or total_deadline)
        if producer_deadline is not None:
            expires = min(expires, now + producer_deadline - wall_clock())
        # Reserve one last jobs read before reporting a timeout, without moving
        # the cap, so a failed producer is not mistaken for a missing artifact.
        jobs_due = min(next_jobs, expires - 1) if last_jobs < expires - 1 else next_jobs
        return expires, jobs_due

    def read_artifacts():
        check_total_deadline()
        artifacts = fetch("artifacts")["artifacts"]
        check_total_deadline()
        return artifacts

    def ready_artifacts(items, name):
        return [item for item in items if item["name"] == name and not item["expired"]]

    def unique_id(ready):
        if len(ready) > 1:
            raise RuntimeError(f"{producer}: ambiguous artifact {artifact}")
        return ready[0]["id"] if ready else None

    completed = False
    while True:
        check_total_deadline()
        artifacts = None
        # The jobs listing can fail even when this attempt's artifact exists.
        # Read the artifact list first whenever both polls are due.
        if clock() >= next_artifacts:
            artifacts = read_artifacts()
            ready = unique_id(ready_artifacts(artifacts, current_name or artifact))
            if ready is not None:
                return ready
        now = clock()
        _, jobs_due = deadlines(now)
        fresh_jobs = now >= jobs_due or (
            artifacts is not None and jobs_unavailable_since is None and not completed
            and ready_artifacts(select_artifacts(artifacts), artifact)
        )
        failed_job = None
        if fresh_jobs:
            completed, artifact_interval, failed_job = refresh_job()
        if (fresh_jobs and jobs_unavailable_since is not None) or (
            artifacts is None and (failed_job is not None or clock() >= next_artifacts)
        ):
            artifacts = read_artifacts()
            ready = unique_id(ready_artifacts(artifacts, current_name or artifact))
            if ready is not None:
                return ready
        if failed_job is not None:
            raise RuntimeError(f"{producer}: producer ended {failed_job['conclusion']} without a usable artifact")
        check_deadlines()
        if artifacts is not None and artifact_interval is not None:
            if jobs_unavailable_since is None:
                ready = unique_id(ready_artifacts(select_artifacts(artifacts), artifact))
            else:
                ready = select_outage_artifact(artifacts) if outage_fallback else None
            if ready is not None:
                return ready
            next_artifacts = clock() + uniform(*artifact_interval)
            if completed and success_missing_deadline is None:
                success_missing_deadline = min(total_deadline, clock() + ARTIFACT_PROPAGATION_GRACE_SECONDS)
        expires, jobs_due = deadlines(clock())
        delay = min(expires, jobs_due, next_artifacts) - clock()
        if delay > 0:
            pause(delay)


def _is_transient_api_error(error):
    if isinstance(error, HTTPError):
        return 500 <= error.code < 600
    # The connection dropped while the reply body was being read: GitHub sent
    # the headers, then closed early. A fresh request usually succeeds.
    if isinstance(error, http.client.IncompleteRead):
        return True
    reason = error.reason if isinstance(error, URLError) else error
    # Resolver codes use a different number space from ordinary socket errors.
    if isinstance(reason, socket.gaierror):
        return reason.errno == socket.EAI_AGAIN
    if isinstance(reason, (TimeoutError, socket.timeout, ConnectionResetError, ConnectionAbortedError, BrokenPipeError)):
        return True
    if isinstance(reason, OSError):
        return reason.errno in (errno.ETIMEDOUT, errno.ECONNRESET, errno.ECONNABORTED, errno.EPIPE)
    if isinstance(reason, str):
        message = reason.lower()
        return any(text in message for text in ("timed out", "connection reset", "connection aborted", "broken pipe"))
    return False


def _api_error_kind(error):
    if isinstance(error, HTTPError):
        return f"HTTP {error.code}"
    reason = error.reason if isinstance(error, URLError) else error
    if isinstance(reason, socket.gaierror) and isinstance(reason.errno, int):
        return f"gaierror {reason.errno}"
    return type(reason).__name__ if isinstance(reason, Exception) else "transport error"


def _close_error_response(error):
    # An HTTP error is also an open response. Close it here, so it is not left
    # for the garbage collector, which on Python 3.14 prints the error text in
    # a warning. Its status code and message stay readable after the close.
    # An error built without a response has nothing to close.
    if isinstance(error, HTTPError) and error.fp is not None:
        error.close()


def _request_json(request, deadline, clock=time.monotonic, pause=time.sleep, open_url=urlopen, *,
                  max_retries=None, on_retry=None, pages=None, label="artifact API",
                  wall_clock=time.time, uniform=random.uniform, log=print):
    retries = 0
    limits = 0
    key = request.full_url if pages is not None else None
    cached = pages.get(key) if pages is not None else None
    if cached:
        request.add_header("If-None-Match", cached[0])
    while True:
        remaining = deadline - clock()
        if remaining <= 0:
            raise TimeoutError("artifact API request exceeded the total wait cap")
        try:
            with open_url(request, timeout=max(0.001, min(30, remaining))) as response:
                result = json.load(response)
                if pages is not None:
                    etag = response.headers.get("ETag")
                    if etag:
                        pages[key] = (etag, result)
                    else:
                        pages.pop(key, None)
                return result
        except Exception as error:
            # Closed on every path: a caller that catches the error and goes
            # on (the job history is optional) must not hold it open either.
            try:
                if cached and isinstance(error, HTTPError) and error.code == 304:
                    return cached[1]
                limit = rate_limit(error, wall_clock(), 60 * 2 ** min(limits, 10))
            finally:
                _close_error_response(error)
            if limit is not None:
                wait_out_rate_limit(limit, deadline, label, clock, wall_clock, pause, log, uniform)
                limits += 1
                continue
            if not _is_transient_api_error(error) or (max_retries is not None and retries >= max_retries):
                raise
            remaining = deadline - clock()
            if remaining <= 0:
                raise
            delay = TRANSIENT_RETRY_DELAYS[min(retries, len(TRANSIENT_RETRY_DELAYS) - 1)]
            if on_retry is not None:
                on_retry(error)
            pause(min(delay, remaining))
            retries += 1


def producer_for_attempt(current, history, producer):
    matches = [job for job in current if job["name"] == producer]
    if matches:
        return matches
    if any(job["name"] == "Preflight (checks and dists)" for job in current):
        return [{"name": producer, "status": "queued", "conclusion": None}]
    previous = [job for job in history if job["name"] == producer]
    return [max(previous, key=lambda job: job["id"])] if previous else []


def originating_attempt(job, history):
    """Attempt that actually ran this producer execution.

    A failed-only rerun copies successful jobs into the new attempt under a new
    job id and the new run_attempt, but keeps their original started_at. Their
    artifact still carries the attempt that produced it, so follow the copy back
    to the earliest attempt with the same start. A producer that really ran
    again has a new start time and keeps its own attempt.
    """
    started = job.get("started_at")
    attempt = job.get("run_attempt")
    if not started or attempt is None:
        return attempt
    same_run = [
        other["run_attempt"]
        for other in history
        if other["name"] == job["name"] and other.get("started_at") == started and other.get("run_attempt") is not None
    ]
    return min(same_run + [attempt])


def artifact_in_producer_interval(job, artifacts, prefix, current_attempt):
    start = _timestamp(job.get("started_at"), job["name"])
    end = _timestamp(job.get("completed_at"), job["name"])
    if start is None or end is None or end < start:
        return None
    name_prefix = prefix + "-"
    matches = []
    for item in artifacts:
        name = item["name"]
        if item["expired"] or not name.startswith(name_prefix):
            continue
        suffix = name.removeprefix(name_prefix)
        if not (suffix.isascii() and suffix.isdecimal()):
            continue
        if not 1 <= int(suffix) <= current_attempt:
            continue
        created = _timestamp(item.get("created_at"), f"{job['name']}: artifact {name}")
        if created is not None and start <= created <= end + ARTIFACT_PROPAGATION_GRACE_SECONDS:
            matches.append(name)
    if len(matches) > 1:
        raise RuntimeError(f"{job['name']}: ambiguous artifacts in producer interval: {', '.join(matches)}")
    return matches[0] if matches else None


class ApiQueryError(RuntimeError):
    pass


class WaitTests(unittest.TestCase):
    def run_wait(self, status="in_progress", conclusion=None, ready=False, timeout=20, max_wait=120, started_at=None):
        now = [0]
        wall = [datetime(2026, 1, 1, tzinfo=timezone.utc).timestamp()]
        calls = []

        def fetch(kind):
            calls.append(kind)
            if kind == "jobs":
                job = {"name": "producer", "status": status, "conclusion": conclusion}
                if started_at is not None:
                    job["started_at"] = datetime.fromtimestamp(wall[0] - started_at, timezone.utc).isoformat()
                return {"jobs": [job]}
            return {"artifacts": [{"name": "artifact", "expired": False, "id": 7}] if ready else []}

        def pause(seconds):
            now[0] += seconds
            wall[0] += seconds

        return wait_for_artifact(fetch, "producer", "artifact", timeout, lambda: now[0], pause, max_wait, lambda: wall[0]), now[0], calls

    def test_artifact_ready(self):
        self.assertEqual(self.run_wait(ready=True)[:2], (7, 0))

    def test_producer_failed(self):
        with self.assertRaisesRegex(RuntimeError, "producer: producer ended failure"):
            self.run_wait(status="completed", conclusion="failure")

    def test_producer_cancelled(self):
        calls = []

        def fetch(kind):
            calls.append(kind)
            return {"jobs": [{"name": "producer", "status": "completed", "conclusion": "cancelled"}]} if kind == "jobs" else {"artifacts": []}

        with self.assertRaisesRegex(RuntimeError, "producer: producer ended cancelled"):
            wait_for_artifact(fetch, "producer", "artifact", 20, lambda: 0, max_wait=120)
        self.assertEqual(calls, ["artifacts", "jobs"])

    def test_producer_timed_out(self):
        with self.assertRaisesRegex(RuntimeError, "producer: producer ended timed_out"):
            self.run_wait(status="completed", conclusion="timed_out")

    def test_success_without_artifact(self):
        with self.assertRaisesRegex(RuntimeError, "producer: producer succeeded without artifact"):
            self.run_wait(status="completed", conclusion="success")

    def test_wait_timeout(self):
        now = [0]
        fetch = lambda kind: {kind: []}
        with self.assertRaisesRegex(RuntimeError, "producer: artifact wait timed out after 23s total cap"):
            wait_for_artifact(fetch, "producer", "artifact", 20, lambda: now[0], lambda seconds: now.__setitem__(0, now[0] + seconds), 23)
        self.assertEqual(now[0], 23)

    def test_queued_producer_at_40_minutes_can_run_60_minutes(self):
        now = [0]
        wall = [datetime(2026, 1, 1, tzinfo=timezone.utc).timestamp()]
        queue_duration = 40 * 60
        producer_runtime = 60 * 60

        def fetch(kind):
            if kind == "jobs":
                if now[0] < queue_duration:
                    return {"jobs": [{"name": "producer", "status": "queued", "conclusion": None}]}
                started_at = datetime.fromtimestamp(wall[0] - (now[0] - queue_duration), timezone.utc).isoformat()
                status = "in_progress" if now[0] < queue_duration + producer_runtime else "completed"
                conclusion = None if status == "in_progress" else "success"
                return {"jobs": [{"name": "producer", "status": status, "conclusion": conclusion, "started_at": started_at}]}
            return {"artifacts": [{"name": "artifact", "expired": False, "id": 7}] if now[0] >= queue_duration + producer_runtime else []}

        def pause(seconds):
            now[0] += seconds
            wall[0] += seconds

        artifact_id = wait_for_artifact(fetch, "producer", "artifact", 120 * 60, lambda: now[0], pause,
                                        wall_clock=lambda: wall[0], uniform=lambda low, high: low)
        self.assertEqual(artifact_id, 7)
        self.assertEqual(now[0], queue_duration + producer_runtime)

    def test_producer_runtime_timeout_starts_at_started_at(self):
        with self.assertRaisesRegex(RuntimeError, "producer: artifact wait timed out after 20s since producer started"):
            self.run_wait(status="in_progress", timeout=20, started_at=21)

    def test_default_total_wait_cap_is_timeout_plus_30_minute_queue_allowance(self):
        now = [0]
        fetch = lambda kind: {"jobs": [{"name": "producer", "status": "queued", "conclusion": None}]} if kind == "jobs" else {"artifacts": []}
        with self.assertRaisesRegex(RuntimeError, "producer: artifact wait timed out after 9000s total cap"):
            wait_for_artifact(fetch, "producer", "artifact", 120 * 60, lambda: now[0], lambda seconds: now.__setitem__(0, now[0] + seconds))
        self.assertEqual(now[0], 150 * 60)

    def test_max_wait_override_below_producer_timeout_is_refused(self):
        with self.assertRaisesRegex(ValueError, "maximum wait override cannot be less than producer timeout"):
            resolve_max_wait_seconds(120 * 60, 119 * 60)

    def test_transient_api_errors_are_retried(self):
        failures = [
            HTTPError("https://example.test", 503, "busy", Message(), None),
            URLError(socket.timeout("timed out")),
            URLError(socket.gaierror(socket.EAI_AGAIN, "temporary lookup failure")),
            socket.gaierror(socket.EAI_AGAIN, "temporary lookup failure"),
            ConnectionResetError("reset"),
            http.client.IncompleteRead(b"", 176166),
        ]
        for failure in failures:
            with self.subTest(failure=type(failure).__name__):
                attempts = [0]
                pauses = []

                def open_url(request, timeout):
                    attempts[0] += 1
                    if attempts[0] == 1:
                        raise failure
                    return io.BytesIO(b'{"ok": true}')

                result = _request_json(None, 100, lambda: 0, pauses.append, open_url)
                self.assertEqual(result, {"ok": True})
                self.assertEqual(attempts[0], 2)
                self.assertEqual(pauses, [1])

    def test_permanent_dns_failure_stops_and_reports_only_the_code(self):
        problem = URLError(socket.gaierror(socket.EAI_NONAME, "private address"))
        pauses = []

        def open_url(request, timeout):
            raise problem

        with self.assertRaises(URLError):
            _request_json(None, 100, lambda: 0, pauses.append, open_url, max_retries=1)
        self.assertEqual(pauses, [])
        self.assertEqual(_api_error_kind(problem), f"gaierror {socket.EAI_NONAME}")

    def test_a_long_transient_outage_is_waited_out_until_the_total_cap(self):
        now = [0.0]
        pauses = []
        attempts = [0]

        def pause(seconds):
            pauses.append(seconds)
            now[0] += seconds

        def open_url(request, timeout):
            attempts[0] += 1
            if attempts[0] <= 12:
                raise HTTPError("https://example.test", 502, "bad gateway", Message(), None)
            return io.BytesIO(b'{"ok": true}')

        result = _request_json(None, 1000, lambda: now[0], pause, open_url)
        self.assertEqual(result, {"ok": True})
        self.assertEqual(pauses, [1, 2, 4, 8, 16, 30, 30, 30, 30, 30, 30, 30])

        now[0] = 0.0
        attempts[0] = 0
        pauses.clear()
        # The outage outlasts the cap: the request gives up at the cap, not before.
        with self.assertRaises(TimeoutError):
            _request_json(None, 20, lambda: now[0], pause, open_url)
        self.assertEqual(sum(pauses), 20)

    def test_failed_only_rerun_reuses_the_successful_producers_attempt(self):
        previous = {"id": 1, "name": "producer", "status": "completed", "conclusion": "success", "run_attempt": 1}
        self.assertEqual(producer_for_attempt([], [previous], "producer"), [previous])

    def test_copied_producer_resolves_to_the_attempt_that_ran_it(self):
        original = {"id": 1, "name": "producer", "run_attempt": 1, "started_at": "2026-10-15T04:59:08Z"}
        copy = {"id": 2, "name": "producer", "run_attempt": 2, "started_at": "2026-10-15T04:59:08Z"}
        self.assertEqual(originating_attempt(copy, [original, copy]), 1)

    def test_rerun_producer_keeps_its_own_attempt(self):
        original = {"id": 1, "name": "producer", "run_attempt": 1, "started_at": "2026-10-15T04:59:08Z"}
        rerun = {"id": 2, "name": "producer", "run_attempt": 2, "started_at": "2026-10-15T05:20:00Z"}
        self.assertEqual(originating_attempt(rerun, [original, rerun]), 2)

    def test_rerun_preflight_prevents_consuming_previous_producer_artifacts(self):
        previous = {"id": 1, "name": "producer", "status": "completed", "conclusion": "success", "run_attempt": 1}
        current = [{"name": "Preflight (checks and dists)"}]
        self.assertEqual(producer_for_attempt(current, [previous], "producer")[0]["status"], "queued")


class ArtifactSelectionTests(unittest.TestCase):
    def setUp(self):
        self.now = 0
        self.routes = []
        self.output = io.StringIO()
        self.current = {
            "id": 4, "name": "producer", "status": "completed", "conclusion": "success", "run_attempt": 4,
            "started_at": "2026-11-27T08:00:00Z", "completed_at": "2026-11-27T08:10:00Z",
        }
        self.history = [self.current]
        self.history_broken = True
        self.artifacts = []
        self.artifact_errors_remaining = 0
        self.failures = {}
        self.pauses = []
        self.attempt = 4
        self.upload_step = None
        self.fake_api = None
        self.conditional = []
        self.wall_start = datetime(2026, 11, 27, 8, tzinfo=timezone.utc).timestamp()
        self.uniform = lambda low, high: high

    def add_artifact(self, attempt, created_at):
        self.artifacts.append({"id": 100 + attempt, "name": f"dist-{attempt}", "expired": False, "created_at": created_at})

    def add_copied_producers_artifact(self):
        self.history_broken = False
        self.history.append(dict(self.current, id=1, run_attempt=1))
        self.add_artifact(1, "2026-11-27T08:09:30Z")

    def run_main(self):
        def pause(seconds):
            self.pauses.append(seconds)
            self.now += seconds

        def open_url(request, timeout):
            route = request.full_url.removeprefix("https://example.test/repos/owner/repo/actions/runs/42")
            self.routes.append(route)
            if self.failures.get(route):
                raise self.failures[route].pop(0)
            if self.fake_api is not None:
                items = self.fake_api(route)
            elif route == "/attempts/4/jobs?per_page=50&page=1":
                items = {"jobs": [self.current], "total_count": 1}
            elif route == "/jobs?filter=all&per_page=50&page=1":
                items = {"jobs": self.history, "total_count": 51 if self.history_broken else len(self.history)}
            elif route == "/jobs?filter=all&per_page=50&page=2" and self.history_broken:
                raise HTTPError(request.full_url, 502, "Bad Gateway; secret-response-header", Message(), None)
            elif route == "/artifacts?per_page=100&page=1":
                if self.artifact_errors_remaining:
                    self.artifact_errors_remaining -= 1
                    raise HTTPError(request.full_url, 503, "busy; secret-response-header", Message(), None)
                items = {"artifacts": self.artifacts, "total_count": len(self.artifacts)}
            else:
                self.fail(f"Unexpected request: {route}")
            data = json.dumps(items).encode()
            etag = '"' + data.hex() + '"'
            headers = Message()
            headers["ETag"] = etag
            if request.get_header("If-none-match") == etag:
                self.conditional.append(route)
                raise HTTPError(request.full_url, 304, "unmodified", headers, io.BytesIO())
            class Response(io.BytesIO):
                def __init__(self):
                    super().__init__(data)
                    self.headers = headers

            return Response()

        request_json = _request_json

        def read_page(request, deadline, **kwargs):
            return request_json(request, deadline, lambda: self.now, pause, open_url,
                                wall_clock=lambda: self.wall_start + self.now, uniform=self.uniform, **kwargs)

        env = {"GITHUB_API_URL": "https://example.test", "GITHUB_REPOSITORY": "owner/repo",
               "GITHUB_RUN_ID": "42", "GITHUB_RUN_ATTEMPT": str(self.attempt), "GH_TOKEN": "test-token"}
        argv = [sys.argv[0], "--producer", "producer", "--artifact", "dist", "--timeout-minutes", "2", "--max-wait-minutes", "2"]
        if self.upload_step is not None:
            argv += ["--upload-step", self.upload_step]
            argv[argv.index("--timeout-minutes") + 1] = "10"
            argv[argv.index("--max-wait-minutes") + 1] = "10"
        wait = wait_for_artifact
        with patch.dict(os.environ, env, clear=True), patch.object(sys, "argv", argv), \
                patch.object(time, "monotonic", lambda: self.now), patch(f"{__name__}._request_json", read_page), \
                patch(f"{__name__}.wait_for_artifact", lambda *a, **kw: wait(*a, clock=lambda: self.now, pause=pause,
                      wall_clock=lambda: self.wall_start + self.now, uniform=self.uniform, **kw)), \
                contextlib.redirect_stdout(self.output), contextlib.redirect_stderr(self.output):
            main()

    def test_ready_current_artifact_skips_unavailable_job_listing(self):
        self.add_artifact(4, "2026-11-27T08:09:30Z")

        def fake_api(route):
            if route.startswith("/attempts/"):
                raise HTTPError(route, 502, "Bad Gateway", Message(), None)
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        self.run_main()
        self.assertIn("artifact 104 ready", self.output.getvalue())
        self.assertEqual(self.routes, ["/artifacts?per_page=100&page=1"])

    def test_current_artifact_appears_while_job_listing_is_down(self):
        def fake_api(route):
            if route.startswith("/attempts/"):
                if self.now >= 15 and not self.artifacts:
                    self.add_artifact(4, "2026-11-27T08:00:15Z")
                raise TimeoutError("connection timed out")
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        self.run_main()
        self.assertIn("artifact 104 ready", self.output.getvalue())
        self.assertEqual(self.now, 15)
        self.assertGreater(self.routes.count("/artifacts?per_page=100&page=1"), 1)

    def test_failed_only_rerun_with_unavailable_jobs_uses_earlier_artifact(self):
        self.attempt = 2
        self.upload_step = "Publish CI artifact"
        self.uniform = lambda low, high: low
        self.add_artifact(1, "2026-11-27T08:09:30Z")
        self.artifacts += [
            dict(self.artifacts[0], id=102, name="dist-2", expired=True),
            dict(self.artifacts[0], id=103, name="dist-3"),
            dict(self.artifacts[0], id=104, name="dist-other-2"),
            dict(self.artifacts[0], id=105, name="dist-01"),
        ]

        def fake_api(route):
            if route.startswith("/attempts/"):
                raise HTTPError(route, 502, "Bad Gateway", Message(), None)
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        self.run_main()
        self.assertIn("artifact 101 ready", self.output.getvalue())
        self.assertEqual(self.now, 121)
        self.assertEqual(self.output.getvalue().count("could not read the job list; using artifact from attempt 1"), 1)

    def test_outage_fallback_uses_newest_unexpired_earlier_artifact(self):
        self.upload_step = "Publish CI artifact"
        self.uniform = lambda low, high: low
        for attempt in (3, 2, 1):
            self.add_artifact(attempt, "2026-11-27T08:09:30Z")
        self.artifacts[0]["expired"] = True

        def fake_api(route):
            if route.startswith("/attempts/"):
                raise HTTPError(route, 502, "Bad Gateway", Message(), None)
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        self.run_main()
        self.assertIn("artifact 102 ready", self.output.getvalue())
        self.assertIn("could not read the job list; using artifact from attempt 2", self.output.getvalue())

    def test_failed_only_rerun_with_healthy_jobs_validates_previous_artifact(self):
        self.attempt = 2
        previous = dict(self.current, id=1, run_attempt=1)
        self.add_artifact(1, "2026-11-27T08:09:30Z")

        def fake_api(route):
            if route == "/attempts/2/jobs?per_page=50&page=1":
                return {"jobs": [], "total_count": 0}
            if route == "/jobs?filter=all&per_page=50&page=1":
                return {"jobs": [previous], "total_count": 1}
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        self.run_main()
        self.assertIn("artifact 101 ready", self.output.getvalue())
        self.assertIn("/jobs?filter=all&per_page=50&page=1", self.routes)
        self.assertEqual(self.now, 0)
        self.assertNotIn("could not read the job list", self.output.getvalue())

    def test_recovered_job_listing_resets_the_outage_before_earlier_artifact_fallback(self):
        self.upload_step = "Publish CI artifact"
        self.uniform = lambda low, high: low
        self.add_artifact(1, "2026-11-27T08:09:30Z")
        jobs_at = []

        def fake_api(route):
            if route.startswith("/attempts/"):
                jobs_at.append(self.now)
                if self.now != 121:
                    raise HTTPError(route, 502, "Bad Gateway", Message(), None)
                job = dict(self.current, status="queued", started_at=None, completed_at=None,
                           steps=[dict(name=self.upload_step, status="queued")])
                return {"jobs": [job], "total_count": 1}
            if self.now >= 155 and len(self.artifacts) == 1:
                self.add_artifact(4, "2026-11-27T08:02:35Z")
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        self.run_main()
        self.assertIn("artifact 104 ready", self.output.getvalue())
        self.assertIn(121, jobs_at)
        self.assertIn(148, jobs_at)
        self.assertNotIn("could not read the job list", self.output.getvalue())

    def test_one_failed_job_listing_does_not_skip_earlier_artifact_validation(self):
        route = "/attempts/4/jobs?per_page=50&page=1"
        self.failures[route] = [HTTPError(route, 502, "Bad Gateway", Message(), None)]
        self.current.update(conclusion="failure")
        self.add_artifact(1, "2026-11-27T08:09:30Z")
        with self.assertRaisesRegex(RuntimeError, "producer ended failure without a usable artifact"):
            self.run_main()
        self.assertEqual(self.routes.count(route), 2)
        self.assertEqual(self.now, 1)
        self.assertNotIn("could not read the job list", self.output.getvalue())

    def test_job_listing_outage_without_artifact_still_hits_the_cap(self):
        def fake_api(route):
            if route.startswith("/attempts/"):
                raise HTTPError(route, 502, "Bad Gateway", Message(), None)
            return {"artifacts": [], "total_count": 0}

        self.fake_api = fake_api
        with self.assertRaisesRegex(RuntimeError, "artifact wait timed out after 120s total cap"):
            self.run_main()
        self.assertEqual(self.now, 120)
        self.assertGreater(self.routes.count("/artifacts?per_page=100&page=1"), 1)

    def test_history_failure_finds_the_original_artifact_on_attempt_four(self):
        self.add_artifact(1, "2026-11-27T08:10:45Z")
        self.run_main()
        self.assertIn("artifact 101 ready", self.output.getvalue())
        self.assertEqual(self.routes.count("/jobs?filter=all&per_page=50&page=2"), 2)
        self.assertEqual(self.now, 1)

    def test_rerun_producer_selects_the_newer_artifact(self):
        self.add_artifact(1, "2026-11-27T07:59:50Z")
        self.add_artifact(4, "2026-11-27T08:09:30Z")
        self.add_artifact(5, "2026-11-27T08:09:40Z")
        self.run_main()
        self.assertIn("artifact 104 ready", self.output.getvalue())

    def test_artifact_outside_producer_interval_is_refused_without_retrying_history_again(self):
        self.add_artifact(1, "2026-11-27T07:59:59Z")
        self.add_artifact(2, "2026-11-27T08:11:01Z")
        with self.assertRaisesRegex(RuntimeError, "producer succeeded without artifact dist"):
            self.run_main()
        self.assertGreater(self.routes.count("/artifacts?per_page=100&page=1"), 1)
        self.assertEqual(self.routes.count("/jobs?filter=all&per_page=50&page=1"), 1)
        self.assertEqual(self.routes.count("/jobs?filter=all&per_page=50&page=2"), 2)
        self.assertEqual(self.output.getvalue().count("history unavailable"), 1)

    def test_history_and_interval_disagreement_names_both_attempts(self):
        self.history_broken = False
        self.add_artifact(1, "2026-11-27T08:09:30Z")
        with self.assertRaisesRegex(RuntimeError, "history selects dist-4.*interval selects dist-1"):
            self.run_main()

    def test_ambiguous_interval_is_refused(self):
        self.add_artifact(1, "2026-11-27T08:09:30Z")
        self.add_artifact(2, "2026-11-27T08:09:40Z")
        with self.assertRaisesRegex(RuntimeError, "ambiguous.*dist-1.*dist-2"):
            self.run_main()

    def test_healthy_history_and_interval_agree_on_copied_producer(self):
        self.add_copied_producers_artifact()
        self.run_main()
        self.assertIn("artifact 101 ready", self.output.getvalue())

    def test_api_retry_logs_status_and_route_at_most_once_a_minute_without_secrets(self):
        self.add_artifact(1, "2026-11-27T08:09:30Z")
        self.artifact_errors_remaining = 7
        self.run_main()
        retry_lines = [line for line in self.output.getvalue().splitlines() if "retrying" in line]
        self.assertEqual(retry_lines, [
            "producer: retrying artifact API query /artifacts?per_page=100&page=1 (HTTP 503)",
            "producer: retrying artifact API query /artifacts?per_page=100&page=1 (HTTP 503)",
            "producer: retrying artifact API query /jobs?filter=all&per_page=50&page=2 (HTTP 502)",
        ])
        self.assertNotIn("test-token", self.output.getvalue())
        self.assertNotIn("secret-response-header", self.output.getvalue())

    def api_limit(self, route, status, headers=(), message="secret-response-body"):
        response_headers = Message()
        response_headers["X-Private"] = "secret-response-header"
        for key, value in headers:
            response_headers[key] = str(value)
        response = io.BytesIO(json.dumps({"message": message, "private": "secret-response-body"}).encode())
        self.failures.setdefault(route, []).append(HTTPError(route, status, "secret-response-reason", response_headers, response))
        return response

    def assert_private_response_omitted(self):
        for secret in ("secret-response-header", "secret-response-body", "secret-response-reason", "test-token"):
            self.assertNotIn(secret, self.output.getvalue())

    def test_primary_403_waits_until_reset_with_jitter_and_logs_once(self):
        route = "/attempts/4/jobs?per_page=50&page=1"
        response = self.api_limit(route, 403, [("X-RateLimit-Remaining", 0), ("X-RateLimit-Reset", int(self.wall_start) + 90)])
        self.add_copied_producers_artifact()
        self.run_main()
        self.assertEqual(self.routes.count(route), 2)
        self.assertEqual(self.pauses, [95])
        waits = [line for line in self.output.getvalue().splitlines() if "rate limit" in line]
        self.assertEqual(waits, ["producer: waiting for primary rate limit until 2026-11-27T08:01:35+00:00"])
        self.assertTrue(response.closed)
        self.assert_private_response_omitted()

    def test_secondary_retry_after_applies_to_optional_history_and_artifact_pages(self):
        history = "/jobs?filter=all&per_page=50&page=2"
        artifacts = "/artifacts?per_page=100&page=1"
        self.api_limit(history, 403, [("Retry-After", 30)])
        self.api_limit(artifacts, 429, [("Retry-After", 30)])
        self.add_artifact(1, "2026-11-27T08:10:45Z")
        self.run_main()
        self.assertEqual(self.routes.count(history), 3)  # Rate limit and two existing 502 attempts.
        self.assertEqual(self.routes.count(artifacts), 2)
        self.assertEqual(self.pauses, [35, 35, 1])
        self.assertEqual(self.output.getvalue().count("waiting for secondary rate limit until"), 2)
        self.assertIn("artifact 101 ready", self.output.getvalue())
        self.assert_private_response_omitted()

    def test_headerless_limit_uses_only_the_documented_message_and_backs_off(self):
        route = "/attempts/4/jobs?per_page=50&page=1"
        self.api_limit(route, 403, message="API rate limit exceeded for installation. secret-response-body")
        self.add_copied_producers_artifact()
        self.run_main()
        self.assertEqual(self.pauses, [65])
        self.assertIn("waiting for primary rate limit until", self.output.getvalue())
        self.assert_private_response_omitted()

    def test_repeated_headerless_secondary_limits_back_off_exponentially(self):
        route = "/attempts/4/jobs?per_page=50&page=1"
        self.upload_step = "Publish CI artifact"
        for _ in range(2):
            self.api_limit(route, 429, message="You have exceeded a secondary rate limit. secret-response-body")
        self.add_copied_producers_artifact()
        self.run_main()
        self.assertEqual(self.pauses, [10, 65, 125])
        self.assert_private_response_omitted()

    def test_rate_limit_beyond_cap_fails_at_once_even_for_optional_history(self):
        route = "/jobs?filter=all&per_page=50&page=1"
        self.api_limit(route, 403, [("x-ratelimit-remaining", 0), ("x-ratelimit-reset", int(self.wall_start) + 600)])
        with self.assertRaisesRegex(RateLimitBeyondCap, "primary rate limit resets in 10 minutes, beyond this job's wait cap"):
            self.run_main()
        self.assertEqual(self.pauses, [])
        self.assertEqual(self.routes.count(route), 1)
        self.assert_private_response_omitted()

    def test_jitter_cannot_use_up_the_remaining_cap(self):
        route = "/attempts/4/jobs?per_page=50&page=1"
        self.api_limit(route, 403, [("Retry-After", 119)])
        self.add_copied_producers_artifact()
        self.run_main()
        self.assertEqual(self.pauses, [119.5])
        self.assertIn("artifact 101 ready", self.output.getvalue())

    def test_permission_403_is_fatal_without_retry_or_response_text(self):
        route = "/attempts/4/jobs?per_page=50&page=1"
        response = self.api_limit(route, 403, message="Resource not accessible by integration: secret-response-body")
        with self.assertRaisesRegex(ApiQueryError, r"artifact API query failed .* \(HTTP 403\)$") as caught:
            self.run_main()
        self.assertNotIn("secret-response-reason", str(caught.exception))
        self.assertEqual(self.routes, ["/artifacts?per_page=100&page=1", route])
        self.assertEqual(self.pauses, [])
        self.assertTrue(response.closed)
        self.assert_private_response_omitted()

    def test_poll_counts_and_per_page_conditional_reuse(self):
        self.attempt = 1
        self.upload_step = "Publish CI artifact"
        self.uniform = lambda low, high: (low + high) / 2
        jobs = "/attempts/1/jobs?per_page=50&page="
        artifacts = "/artifacts?per_page=100&page="

        def fake_api(route):
            if route == jobs + "1":
                # Put the producer on page two: both pages must retain independent validators.
                return {"jobs": [{"name": f"consumer {n}"} for n in range(50)], "total_count": 51}
            if route == jobs + "2":
                step = dict(name=self.upload_step, status="queued" if self.now < 210 else "in_progress")
                job = dict(self.current, status="in_progress", completed_at=None, run_attempt=1, steps=[step])
                return {"jobs": [job], "total_count": 51}
            if route == artifacts + "1":
                if self.now >= 240 and not self.artifacts:
                    self.add_artifact(1, "2026-11-27T08:04:00Z")
                return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}
            self.fail(f"Unexpected request: {route}")

        self.fake_api = fake_api
        self.run_main()
        self.assertEqual(self.now, 240.5)
        self.assertEqual(self.routes[0], artifacts + "1")
        self.assertEqual(self.routes.count(jobs + "1"), 9)
        self.assertEqual(self.routes.count(jobs + "2"), 9)
        self.assertEqual(self.routes.count(artifacts + "1"), 3)
        self.assertEqual(self.conditional.count(jobs + "1"), 8)
        self.assertEqual(self.conditional.count(jobs + "2"), 7)
        self.assertEqual(self.conditional.count(artifacts + "1"), 1)
        self.assertEqual((len(self.routes), len(self.routes) - len(self.conditional)), (21, 5))
        self.assertIn("artifact 101 ready", self.output.getvalue())

    def test_missing_upload_step_falls_back_to_artifact_polling(self):
        self.upload_step = "Publish CI artifact"
        self.current.update(status="in_progress", completed_at=None, steps=[{"name": "Renamed", "status": "queued"}])

        def fake_api(route):
            if route.startswith("/attempts/"):
                return {"jobs": [self.current], "total_count": 1}
            if self.now >= 25:
                self.add_artifact(4, "2026-11-27T08:00:25Z")
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        self.run_main()
        self.assertEqual(self.now, 25)
        self.assertEqual(self.routes, ["/artifacts?per_page=100&page=1", "/attempts/4/jobs?per_page=50&page=1",
                                       "/artifacts?per_page=100&page=1"])

    def test_late_waiter_uses_one_request_when_upload_is_already_complete(self):
        self.upload_step = "Publish CI artifact"
        self.now = 120
        self.current.update(status="in_progress", completed_at=None,
                            steps=[{"name": self.upload_step, "status": "completed"}])
        self.add_artifact(4, "2026-11-27T08:01:30Z")
        self.run_main()
        self.assertIn("artifact 104 ready", self.output.getvalue())
        self.assertEqual(self.routes, ["/artifacts?per_page=100&page=1"])
        self.assertEqual(self.pauses, [10])  # Startup jitter only, no polling delay.

    def test_artifact_can_wake_a_waiter_that_last_saw_a_queued_producer_without_steps(self):
        self.upload_step = "Publish CI artifact"
        self.uniform = lambda low, high: low

        def fake_api(route):
            if route.startswith("/attempts/"):
                job = dict(self.current, status="queued" if self.now == 0 else "in_progress",
                           started_at=None if self.now == 0 else self.current["started_at"], completed_at=None)
                return {"jobs": [job], "total_count": 1}
            if self.now >= 12 and not self.artifacts:
                self.add_artifact(4, "2026-11-27T08:00:12Z")
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        self.run_main()
        self.assertIn("artifact 104 ready", self.output.getvalue())
        self.assertEqual(self.now, 12)
        self.assertEqual(sum(route.startswith("/attempts/") for route in self.routes), 1)

    def test_failure_after_upload_starts_is_seen_on_the_next_jobs_check(self):
        self.upload_step = "Publish CI artifact"
        self.uniform = lambda low, high: 0 if low == 0 else high

        def fake_api(route):
            if route.startswith("/attempts/"):
                job = dict(self.current, status="in_progress" if self.now < 1 else "completed",
                           conclusion="failure", steps=[dict(name=self.upload_step, status="in_progress")])
                return {"jobs": [job], "total_count": 1}
            return {"artifacts": [], "total_count": 0}

        self.fake_api = fake_api
        with self.assertRaisesRegex(RuntimeError, "producer: producer ended failure without a usable artifact"):
            self.run_main()
        self.assertEqual(self.now, 65)
        self.assertEqual(sum(route.startswith("/attempts/") for route in self.routes), 2)

    def test_earlier_artifact_cannot_hide_a_new_producer_failure(self):
        self.upload_step = "Publish CI artifact"
        self.uniform = lambda low, high: low

        def fake_api(route):
            if route.startswith("/attempts/"):
                job = dict(self.current, status="in_progress" if self.now == 0 else "completed",
                           conclusion="failure", steps=[dict(name=self.upload_step, status="in_progress")])
                return {"jobs": [job], "total_count": 1}
            if self.now and not self.artifacts:
                self.add_artifact(1, "2026-11-27T08:00:05Z")
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        with self.assertRaisesRegex(RuntimeError, "producer ended failure without a usable artifact"):
            self.run_main()
        self.assertEqual(self.now, 60)

    def test_last_jobs_check_preserves_the_failure_before_the_cap(self):
        now = [0]
        calls = []

        def fetch(kind):
            calls.append((now[0], kind))
            if kind == "jobs":
                return {kind: [dict(name="producer", status="completed" if now[0] > 14 else "queued", conclusion="cancelled")]}
            return {kind: []}

        with self.assertRaisesRegex(RuntimeError, "producer ended cancelled"):
            wait_for_artifact(fetch, "producer", "dist", 20, lambda: now[0],
                              lambda delay: now.__setitem__(0, now[0] + delay), max_wait=20)
        self.assertEqual([at for at, kind in calls if kind == "jobs"], [0, 19])

    def test_matching_earlier_attempt_outside_window_is_refused_even_when_history_works(self):
        self.add_copied_producers_artifact()
        self.artifacts[0]["created_at"] = "2026-11-27T08:11:01Z"
        with self.assertRaisesRegex(RuntimeError, "producer succeeded without artifact dist"):
            self.run_main()

    def test_an_in_progress_producer_cannot_reuse_an_artifact_predating_its_start(self):
        previous = dict(self.current, id=1, run_attempt=1, status="in_progress", completed_at=None)
        self.add_artifact(1, "2026-11-27T07:59:59Z")

        def fake_api(route):
            if route.startswith("/attempts/"):
                return {"jobs": [], "total_count": 0}
            if route.startswith("/jobs?"):
                return {"jobs": [previous], "total_count": 1}
            return {"artifacts": self.artifacts, "total_count": len(self.artifacts)}

        self.fake_api = fake_api
        with self.assertRaisesRegex(RuntimeError, "artifact wait timed out"):
            self.run_main()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--producer", required=True)
    parser.add_argument("--artifact", required=True)
    parser.add_argument("--timeout-minutes", type=float, required=True)
    parser.add_argument("--max-wait-minutes", type=float)
    parser.add_argument("--upload-step", help="Producer step name reported by the Jobs API")
    args = parser.parse_args()
    if not 0 < args.timeout_minutes <= 360:
        parser.error("timeout must be positive and no more than six hours")
    if args.max_wait_minutes is not None and not 0 < args.max_wait_minutes <= 360:
        parser.error("maximum wait must be positive and no more than six hours")
    producer_timeout = args.timeout_minutes * 60
    override = args.max_wait_minutes * 60 if args.max_wait_minutes is not None else None
    try:
        max_wait = resolve_max_wait_seconds(producer_timeout, override)
    except ValueError as error:
        parser.error(str(error))
    base = os.environ["GITHUB_API_URL"] + "/repos/" + os.environ["GITHUB_REPOSITORY"] + "/actions/runs/" + os.environ["GITHUB_RUN_ID"]
    attempt = int(os.environ["GITHUB_RUN_ATTEMPT"])
    deadline = time.monotonic() + max_wait
    selected_job = None
    selected_attempt = attempt
    history_unavailable = False
    last_retry_log = {}
    pages = {}

    def log(message):
        print(message, file=sys.stderr, flush=True)

    def log_retry(route, error):
        now = time.monotonic()
        if route in last_retry_log and now - last_retry_log[route] < RETRY_LOG_INTERVAL_SECONDS:
            return
        last_retry_log[route] = now
        log(f"{args.producer}: retrying artifact API query {route} ({_api_error_kind(error)})")

    def request_page(route, max_retries, defer_transient):
        request = Request(base + route, headers={
            "Authorization": "Bearer " + os.environ["GH_TOKEN"],
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
        })
        try:
            # An authorized 304 does not count against GitHub's primary REST limit.
            return _request_json(request, deadline, max_retries=0 if defer_transient else max_retries,
                                 on_retry=lambda error: log_retry(route, error),
                                 pages=pages, label=args.producer, log=log)
        except RateLimitBeyondCap:
            raise
        except Exception as error:
            if defer_transient and _is_transient_api_error(error):
                # Retry through the polling loop so an outage on the jobs
                # endpoint does not also block reads of the artifact list.
                log_retry(route, error)
                raise JobListUnavailable from None
            raise ApiQueryError(f"{args.producer}: artifact API query failed for {route} ({_api_error_kind(error)})") from None

    def inventory(route, kind, max_retries=None, *, defer_transient=False):
        page_size = JOBS_PAGE_SIZE if kind == "jobs" else 100
        query = route + f"per_page={page_size}&page="
        first = request_page(query + "1", max_retries, defer_transient)
        items = first[kind].copy()
        for page in range(2, (first["total_count"] + page_size - 1) // page_size + 1):
            items.extend(request_page(query + str(page), max_retries, defer_transient)[kind])
        return items

    def job_history():
        nonlocal history_unavailable
        if attempt == 1:
            return []  # The first attempt has no earlier producer execution to look up.
        if not history_unavailable:
            try:
                return inventory("/jobs?filter=all&", "jobs", max_retries=1)
            except ApiQueryError as error:
                history_unavailable = True
                print(f"{error}; history unavailable, using the producer's interval", file=sys.stderr, flush=True)
        return None

    def fetch(kind):
        nonlocal selected_job, selected_attempt
        if kind == "jobs":
            current = inventory(f"/attempts/{attempt}/jobs?", "jobs", defer_transient=True)
            history_needed = not any(job["name"] in (args.producer, "Preflight (checks and dists)") for job in current)
            history = job_history() if history_needed else None
            matches = producer_for_attempt(current, history or [], args.producer)
            selected_job = matches[0] if len(matches) == 1 else None
            selected_attempt = attempt if history is not None else None
            if selected_job and selected_job["status"] == "completed" and selected_job["conclusion"] == "success":
                if not history_needed:
                    history = job_history()
                selected_attempt = (originating_attempt(selected_job, history) or attempt) if history is not None else None
            elif selected_job:
                selected_attempt = selected_job.get("run_attempt") or attempt
            return {"jobs": matches}

        return {"artifacts": inventory("/artifacts?", "artifacts")}

    def select_artifacts(artifacts):
        expected_name = f"{args.artifact}-{selected_attempt}" if selected_attempt is not None else None
        if not selected_job:
            return []
        if selected_job["status"] == "completed":
            interval_name = artifact_in_producer_interval(selected_job, artifacts, args.artifact, attempt)
            if expected_name and interval_name and expected_name != interval_name:
                raise RuntimeError(f"{args.producer}: history selects {expected_name}, but interval selects {interval_name}")
            expected_name = interval_name
        elif selected_job["status"] == "in_progress":
            start = _timestamp(selected_job.get("started_at"), args.producer)
            if start is None:
                return []
            artifacts = [item for item in artifacts if item["name"] == expected_name
                         and (created := _timestamp(item.get("created_at"), args.producer)) is not None
                         and created >= start]
        else:
            return []
        matches = [item for item in artifacts if item["name"] == expected_name]
        return [dict(item, name=args.artifact) for item in matches]

    def select_outage_artifact(artifacts):
        by_attempt = {}
        prefix = args.artifact + "-"
        for item in artifacts:
            if item["expired"] or not item["name"].startswith(prefix):
                continue
            suffix = item["name"].removeprefix(prefix)
            if not (suffix.isascii() and suffix.isdecimal() and not suffix.startswith("0")):
                continue
            earlier_attempt = int(suffix)
            if 1 <= earlier_attempt < attempt:
                by_attempt.setdefault(earlier_attempt, []).append(item)
        if not by_attempt:
            return None
        newest = max(by_attempt)
        if len(by_attempt[newest]) != 1:
            raise RuntimeError(f"{args.producer}: ambiguous artifact {prefix}{newest}")
        # Without the job list the producer's state is unknown. An earlier
        # attempt's artifact is still the build of this same commit, so using
        # it is safe: the workflow's final job, the one branch rules require,
        # fails the run by itself if this attempt's producer fails.
        log(f"{args.producer}: could not read the job list; using artifact from attempt {newest}")
        return by_attempt[newest][0]["id"]

    print(
        f"Waiting for {args.producer}: {args.artifact} (producer runtime {args.timeout_minutes:g} minutes, "
        f"total wait at most {max_wait / 60:g} minutes)",
        flush=True,
    )
    artifact_id = wait_for_artifact(fetch, args.producer, args.artifact, producer_timeout, max_wait=max_wait,
                                    upload_step=args.upload_step, total_deadline=deadline,
                                    current_name=f"{args.artifact}-{attempt}", select_artifacts=select_artifacts,
                                    select_outage_artifact=select_outage_artifact)
    print(f"{args.producer}: artifact {artifact_id} ready", flush=True)
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            output.write(f"artifact-id={artifact_id}\n")


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        unittest.main(argv=[sys.argv[0]], verbosity=2)
    else:
        try:
            main()
        except Exception as error:
            sys.exit(str(error))
