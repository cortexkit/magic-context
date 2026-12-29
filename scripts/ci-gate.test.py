#!/usr/bin/env python3
"""Focused tests for exact-run selection and bounded, fail-fast CI waits."""

from contextlib import redirect_stderr, redirect_stdout
import importlib.util
from io import StringIO
import json
from pathlib import Path
import runpy
import sys
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("ci_gate", Path(__file__).with_name("ci-gate.py"))
assert spec and spec.loader
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)
SHA = "a" * 40
SLOW_JOBS = [{"name": f"Slow unit ({mode})", "status": "completed", "conclusion": "success"}
             for mode in ("normal", "assertions")]


class GateTests(unittest.TestCase):
    def setUp(self):
        # These tests cover the CI lane without the standalone native workflows.
        native = patch.object(gate, "native_workflows_for_branch", return_value=[])
        native.start()
        self.addCleanup(native.stop)

    def test_ck_mc_verifies_named_jobs_on_exact_branch_push(self):
        branch = "release-line"
        ci = {"id": 1, "name": "CI", "head_sha": SHA, "head_branch": branch, "event": "push",
              "status": "completed", "conclusion": "success"}
        smoke = dict(ci, id=2, name="Smoke (opencode bring-up on Linux)")
        macos = dict(ci, id=6, name="CI (macOS native)")
        windows = dict(ci, id=7, name="CI (Windows Rust)")
        runs = [ci, smoke, macos, windows, dict(ci, id=3, event="pull_request"), dict(smoke, id=4, head_sha="b" * 40),
                dict(ci, id=5, head_branch="master")]
        ci_jobs = [{"status": "completed", "conclusion": "success", "name": name} for name in (
            "CI (required)", "Rust (mc-module integration)", "Rust (mc-module lib 1/4)",
            "Rust (mc-module lib 2/4)", "Rust (mc-module lib 3/4)", "Rust (mc-module lib 4/4)",
            "Rust (mc-module native Linux arm64)",
        )]
        macos_jobs = [{"status": "completed", "conclusion": "success", "name": name} for name in (
            "Rust (mc-module native macOS arm64)", "Rust (mc-module native macOS x64)",
        )]
        smoke_jobs = [{"status": "completed", "conclusion": "success", "name": name} for name in (
            "opencode HTTP probe (127.0.0.1)", "opencode HTTP probe (0.0.0.0)",
        )]
        for route, bad_jobs, failing_job in (
            (gate.jobs_route(1), ci_jobs[:-1] + [dict(ci_jobs[-1], conclusion="skipped")], "native Linux arm64"),
            (gate.jobs_route(6), [dict(macos_jobs[0], conclusion="cancelled"), macos_jobs[1]], "native macOS arm64"),
            (gate.jobs_route(6), macos_jobs[:-1], "native macOS x64"),
            (gate.jobs_route(6), macos_jobs[:-1] + [dict(macos_jobs[-1], conclusion="failure")], "native macOS x64"),
            (gate.jobs_route(2), smoke_jobs[:-1], "0.0.0.0"),
            (gate.jobs_route(2), smoke_jobs + smoke_jobs[:1], "127.0.0.1"),
            (None, [], None),
        ):
            with self.subTest(route=route, failing_job=failing_job):
                jobs = {gate.jobs_route(1): ci_jobs, gate.jobs_route(2): smoke_jobs, gate.jobs_route(6): macos_jobs}
                if route:
                    jobs[route] = bad_jobs
                with patch.object(gate, "workflow_runs", return_value=runs), \
                        patch.object(gate, "inventory", side_effect=lambda path, key, **_: jobs[path]):
                    if failing_job:
                        with self.assertRaises(RuntimeError) as error:
                            gate.verify_ck_mc(SHA, branch)
                        self.assertIn(failing_job, str(error.exception))
                    else:
                        gate.verify_ck_mc(SHA, branch)

    def test_latest_run_excludes_wrong_sha_branch_event_and_name(self):
        good = {"id": 1, "name": "CI", "head_sha": SHA, "head_branch": "train/check-pr-123", "event": "push"}
        runs = [good, dict(good, id=2), dict(good, id=3, head_sha="b" * 40),
                dict(good, id=4, head_branch="master"), dict(good, id=5, event="pull_request"),
                dict(good, id=6, name="Smoke")]
        self.assertEqual(gate.latest_run(runs, SHA, "CI", "train/check-pr-123"), dict(good, id=2))

    def test_ck_mc_refuses_missing_running_or_red_native_workflow(self):
        for required, other in ((MACOS, WINDOWS), (WINDOWS, MACOS)):
            for candidate, reason in (
                (dict(required, head_sha="b" * 40), "missing or not completed"),
                (dict(required, status="in_progress", conclusion=None), "missing or not completed"),
                (dict(required, conclusion="failure"), "failure"),
                (dict(required, conclusion="cancelled"), "cancelled"),
            ):
                with self.subTest(workflow=required["name"], candidate=candidate), \
                        patch.object(gate, "workflow_runs", return_value=[GREEN, SMOKE, other, candidate]), \
                        patch.object(gate, "inventory") as jobs:
                    with self.assertRaises(RuntimeError) as error:
                        gate.verify_ck_mc(SHA, GREEN["head_branch"])
                    self.assertIn(required["name"], str(error.exception))
                    self.assertIn(reason, str(error.exception))
                    jobs.assert_not_called()

    def test_failed_job_on_later_page_is_not_hidden(self):
        pages = '[{"jobs": []}, {"jobs": [{"name": "late job", "conclusion": "failure"}]}]'
        with patch.object(gate.subprocess, "run") as command:
            command.return_value.stdout = pages
            self.assertEqual(gate.inventory("actions/runs/1/jobs?per_page=100", "jobs"),
                             [{"name": "late job", "conclusion": "failure"}])
            self.assertIn("--paginate", command.call_args.args[0])

    def test_missing_run_times_out_instead_of_passing(self):
        now = [0]
        with patch.object(gate, "workflow_runs", return_value=[]), patch.object(gate, "latest_run", return_value=None), \
                patch.object(gate.time, "monotonic", side_effect=lambda: now[0]), \
                patch.object(gate.time, "sleep", side_effect=lambda seconds: now.__setitem__(0, now[0] + seconds)):
            with self.assertRaisesRegex(RuntimeError, "timed out after 23s"):
                gate.wait_ci(SHA, "train/check-pr-123", 23, 10)
        self.assertEqual(now[0], 23)

    def test_unsuccessful_run_refuses_even_without_failed_job(self):
        for conclusion in ("failure", "cancelled", "timed_out", "skipped", "neutral", None):
            with self.subTest(conclusion=conclusion), \
                    patch.object(gate, "latest_run", return_value={"id": 1, "status": "completed", "conclusion": conclusion}), \
                    patch.object(gate, "inventory", return_value=[]):
                with self.assertRaisesRegex(RuntimeError, "CI run 1:"):
                    gate.wait_ci(SHA, "train/check-pr-123", 23, 10)

    def test_unsuccessful_job_fails_before_run_completes(self):
        for conclusion in ("failure", "cancelled", "timed_out", "action_required", "startup_failure", "stale"):
            with self.subTest(conclusion=conclusion), \
                    patch.object(gate, "latest_run", return_value={"id": 1, "status": "in_progress"}), \
                    patch.object(gate, "inventory", return_value=[{"name": "broken job", "conclusion": conclusion}]):
                with self.assertRaisesRegex(RuntimeError, f"CI job broken job: {conclusion}"):
                    gate.wait_ci(SHA, "train/check-pr-123", 23, 10)

    def test_wait_follows_latest_job_attempt_during_rerun(self):
        old_failure = {"name": "Rust shard", "run_attempt": 1, "status": "completed", "conclusion": "failure"}
        for final_conclusion in ("success", "failure"):
            now = [0]
            polls = []
            job_routes = []

            def command(args, **kwargs):
                route = args[-1]
                if "/jobs?" in route:
                    job_routes.append(route)
                    job = dict(old_failure, run_attempt=2, status="in_progress" if len(polls) == 1 else "completed",
                               conclusion=None if len(polls) == 1 else final_conclusion)
                    # The API's latest filter omits earlier executions of a job.
                    jobs = [job, *SLOW_JOBS] if "filter=latest" in route else [old_failure, job, *SLOW_JOBS]
                    pages = [{"jobs": jobs}]
                else:
                    polls.append(route)
                    pages = [{"workflow_runs": [{
                        "id": 1, "name": "CI", "head_sha": SHA, "head_branch": "train/check-pr-123",
                        "event": "push", "run_attempt": 2,
                        "status": "in_progress" if len(polls) == 1 else "completed",
                        "conclusion": None if len(polls) == 1 else final_conclusion,
                    }]}]
                self.assertIn("--paginate", args)
                self.assertIn("--slurp", args)
                return gate.subprocess.CompletedProcess(args, 0, stdout=json.dumps(pages))

            with self.subTest(conclusion=final_conclusion), \
                    patch.object(gate.subprocess, "run", side_effect=command), \
                    patch.object(gate.time, "monotonic", side_effect=lambda: now[0]), \
                    patch.object(gate.time, "sleep", side_effect=lambda seconds: now.__setitem__(0, now[0] + seconds)):
                if final_conclusion == "success":
                    gate.wait_ci(SHA, "train/check-pr-123", 23, 10)
                else:
                    with self.assertRaisesRegex(RuntimeError, "CI job Rust shard: failure"):
                        gate.wait_ci(SHA, "train/check-pr-123", 23, 10)
                self.assertEqual(len(polls), 2)
                self.assertEqual(job_routes, ["repos/cortexkit/magic-context/actions/runs/1/jobs?filter=latest&per_page=50"] * 2)

    def test_latest_slow_run_ignores_fast_master_but_not_newer_failed_candidate(self):
        candidate = {"id": 1, "name": "CI", "head_sha": SHA, "head_branch": "train/check-pr-123", "event": "push"}
        runs = [candidate, dict(candidate, id=3, head_branch="master"),
                dict(candidate, id=2, conclusion="failure"), dict(candidate, id=4, head_sha="b" * 40)]
        self.assertEqual(gate.latest_run(runs, SHA, "CI", "train/check-pr-123"), dict(candidate, id=2, conclusion="failure"))

    def test_check_branch_success_requires_both_slow_modes(self):
        for jobs in ([], SLOW_JOBS[:1], [dict(job, conclusion="skipped") for job in SLOW_JOBS]):
            with self.subTest(jobs=jobs), \
                    patch.object(gate, "latest_run", return_value={"id": 1, "status": "completed", "conclusion": "success"}), \
                    patch.object(gate, "inventory", return_value=jobs):
                with self.assertRaisesRegex(RuntimeError, "required slow lane"):
                    gate.wait_ci(SHA, "train/check-pr-123", 23, 10)
        with patch.object(gate, "latest_run", return_value={"id": 1, "status": "completed", "conclusion": "success"}), \
                patch.object(gate, "inventory", return_value=SLOW_JOBS):
            gate.wait_ci(SHA, "train/check-pr-123", 23, 10)


GREEN = {"id": 7, "name": "CI", "head_sha": SHA, "head_branch": "train/check-pr-123",
         "event": "push", "status": "completed", "conclusion": "success"}
SMOKE = dict(GREEN, id=8, name="Smoke (opencode bring-up on Linux)")
MACOS = dict(GREEN, id=9, name="CI (macOS native)")
WINDOWS = dict(GREEN, id=10, name="CI (Windows Rust)")
NATIVE_PATHS = (".github/workflows/ci-macos-native.yml", ".github/workflows/ci-rust-windows.yml")
RUNS_ROUTE = f"actions/runs?head_sha={SHA}&per_page=100"
JOBS_ROUTE = "actions/runs/7/jobs?filter=latest&per_page=50"
GREEN_RUNS = json.dumps([{"workflow_runs": [GREEN]}])
GREEN_JOBS = json.dumps([{"jobs": SLOW_JOBS}])


def http_error(status, body, headers=""):
    # gh --include puts headers inside the slurped output, before each page body.
    return gate.subprocess.CalledProcessError(
        1, "gh", output=f"[HTTP/2.0 {status}\n{headers}\r\n{body}]\n", stderr=f"gh: HTTP {status}\n")


class WaitTests(unittest.TestCase):
    def run_wait(self, replies, timeout=300, interval=10, *, branch=GREEN["head_branch"],
                 native_paths=(), mode="wait"):
        remaining_replies = iter(replies)
        self.now, self.sleeps, self.call_timeouts = 0, [], []

        def command(args, **kwargs):
            if args[0] == "git":
                if args[1] == "ls-tree":
                    self.assertEqual(args[2:], ["--full-tree", "--name-only", SHA, "--", *NATIVE_PATHS])
                    stdout = "\n".join(native_paths)
                else:
                    self.assertEqual(args[1], "show")
                    revision, path = args[2].split(":", 1)
                    self.assertEqual(revision, SHA)
                    self.assertIn(path, native_paths)
                    stdout = (Path(__file__).resolve().parents[1] / path).read_text()
                return gate.subprocess.CompletedProcess(args, 0, stdout=stdout)
            self.assertEqual(args[0], "gh")
            expected_route, reply = next(remaining_replies)
            self.assertEqual(args[-1], f"repos/cortexkit/magic-context/{expected_route}")
            self.assertIn("--paginate", args)
            self.assertIn("--slurp", args)
            self.call_timeouts.append(kwargs["timeout"])
            if reply is None:
                self.now += kwargs["timeout"]
                raise gate.subprocess.TimeoutExpired(args, kwargs["timeout"])
            if isinstance(reply, Exception):
                raise reply
            return gate.subprocess.CompletedProcess(args, 0, stdout=reply)

        def sleep(seconds):
            self.sleeps.append(seconds)
            self.now += seconds

        script = str(Path(__file__).with_name("ci-gate.py"))
        argv = [script, mode, SHA, "--branch", branch,
                "--timeout", str(timeout), "--interval", str(interval)]
        stderr, stdout = StringIO(), StringIO()
        with patch.object(gate.subprocess, "run", side_effect=command), patch.object(sys, "argv", argv), \
                patch.object(gate.time, "monotonic", side_effect=lambda: self.now), \
                patch.object(gate.time, "sleep", side_effect=sleep), redirect_stderr(stderr), redirect_stdout(stdout):
            try:
                runpy.run_path(script, run_name="__main__")
            except SystemExit as error:
                code = error.code
                # sys.exit(string) prints the string and exits 1 in the CLI.
                if isinstance(code, str):
                    print(code, file=stderr)
                    code = 1
            else:
                code = 0
        return code, stderr.getvalue().splitlines()

    def test_wait_passes_after_both_native_workflows_are_green(self):
        ci = dict(GREEN, run_attempt=1)
        running = dict(WINDOWS, status="in_progress", conclusion=None)
        code, lines = self.run_wait([
            (RUNS_ROUTE, json.dumps([{"workflow_runs": [ci, MACOS, running]}])),
            (JOBS_ROUTE, GREEN_JOBS),
            (RUNS_ROUTE, json.dumps([{"workflow_runs": [ci, MACOS, WINDOWS]}])),
        ], native_paths=NATIVE_PATHS)
        self.assertEqual(code, 0, lines)
        self.assertEqual(self.sleeps, [10])
        self.assertEqual(len(self.call_timeouts), 3)  # two polls, one CI job inventory

    def test_wait_rechecks_primary_jobs_if_ci_reruns_while_native_workflow_is_pending(self):
        ci = dict(GREEN, run_attempt=1)
        rerun = dict(ci, run_attempt=2)
        code, lines = self.run_wait([
            (RUNS_ROUTE, json.dumps([{"workflow_runs": [ci, MACOS]}])),
            (JOBS_ROUTE, GREEN_JOBS),
            (RUNS_ROUTE, json.dumps([{"workflow_runs": [rerun, MACOS, WINDOWS]}])),
            (JOBS_ROUTE, json.dumps([{"jobs": SLOW_JOBS[:1]}])),
        ], native_paths=NATIVE_PATHS)
        self.assertEqual(code, 1, lines)
        self.assertIn("required slow lane did not succeed", lines[-1])
        self.assertEqual(self.sleeps, [10])

    def test_wait_fails_for_either_native_workflow_even_with_older_success(self):
        for workflow in (MACOS, WINDOWS):
            for conclusion in ("failure", "cancelled"):
                with self.subTest(workflow=workflow["name"], conclusion=conclusion):
                    red = dict(workflow, id=21, conclusion=conclusion)
                    reply = json.dumps([{"workflow_runs": [GREEN, MACOS, WINDOWS, red]}])
                    code, lines = self.run_wait([(RUNS_ROUTE, reply)], native_paths=NATIVE_PATHS)
                    self.assertEqual(code, 1, lines)
                    self.assertIn(f"{workflow['name']} run 21: {conclusion}", lines[-1])
                    self.assertEqual(self.sleeps, [])

    def test_wait_times_out_when_required_native_workflow_is_missing(self):
        impostors = [dict(WINDOWS, head_branch="master"), dict(WINDOWS, head_sha="b" * 40),
                     dict(WINDOWS, event="workflow_dispatch")]
        reply = json.dumps([{"workflow_runs": [dict(GREEN, run_attempt=1), MACOS, *impostors]}])
        code, lines = self.run_wait([(RUNS_ROUTE, reply), (JOBS_ROUTE, GREEN_JOBS),
                                     (RUNS_ROUTE, reply), (RUNS_ROUTE, reply)], timeout=23, native_paths=NATIVE_PATHS)
        self.assertEqual(code, 3, lines)
        self.assertIn(f"CI (Windows Rust) for {SHA}", lines[-1])
        self.assertIn("timed out after 23s", lines[-1])
        self.assertEqual(self.sleeps, [10, 10, 3])

    def test_wait_skips_native_workflows_outside_their_push_filters(self):
        for branch, paths in (("feature/example", NATIVE_PATHS), ("master", ())):
            with self.subTest(branch=branch):
                reply = json.dumps([{"workflow_runs": [dict(GREEN, head_branch=branch)]}])
                code, lines = self.run_wait([(RUNS_ROUTE, reply), (JOBS_ROUTE, GREEN_JOBS)],
                                            branch=branch, native_paths=paths)
                self.assertEqual(code, 0, lines)
                self.assertEqual(self.sleeps, [])

    def test_wait_applies_push_filters_for_each_workflow(self):
        branch = "0.50"  # Windows lists it; macOS does not.
        reply = json.dumps([{"workflow_runs": [dict(run, head_branch=branch) for run in (GREEN, WINDOWS)]}])
        code, lines = self.run_wait([(RUNS_ROUTE, reply), (JOBS_ROUTE, GREEN_JOBS)],
                                    branch=branch, native_paths=NATIVE_PATHS)
        self.assertEqual(code, 0, lines)
        self.assertEqual(self.sleeps, [])

    def test_wait_smoke_stays_independent_of_native_workflows(self):
        reply = json.dumps([{"workflow_runs": [SMOKE, dict(WINDOWS, conclusion="failure")]}])
        jobs = [{"name": f"opencode HTTP probe ({host})", "status": "completed", "conclusion": "success"}
                for host in ("127.0.0.1", "0.0.0.0")]
        code, lines = self.run_wait([(RUNS_ROUTE, reply), (gate.jobs_route(8), json.dumps([{"jobs": jobs}]))],
                                    native_paths=NATIVE_PATHS, mode="wait-smoke")
        self.assertEqual(code, 0, lines)
        self.assertEqual(self.sleeps, [])

    def test_wait_retries_jobs_timeout_then_succeeds(self):
        code, lines = self.run_wait([(RUNS_ROUTE, GREEN_RUNS), (JOBS_ROUTE, None),
                                     (RUNS_ROUTE, GREEN_RUNS), (JOBS_ROUTE, GREEN_JOBS)])
        self.assertEqual(code, 0, lines)
        self.assertEqual(self.sleeps, [15])
        self.assertEqual(len(lines), 1)
        self.assertIn("timed out after 60 seconds; retrying in 15s", lines[0])

    def test_wait_retries_two_502_responses_without_outpacing_normal_polls(self):
        bad_gateway = http_error(502, "Bad gateway")
        code, lines = self.run_wait([(RUNS_ROUTE, bad_gateway)] * 2 +
                                    [(RUNS_ROUTE, GREEN_RUNS), (JOBS_ROUTE, GREEN_JOBS)], interval=20)
        self.assertEqual(code, 0, lines)
        self.assertEqual(self.sleeps, [20, 30])
        self.assertEqual(len(lines), 2)
        for line in lines:
            self.assertIn("HTTP 502", line)
            self.assertIn("Bad gateway", line)

    def test_unreachable_github_uses_the_wait_budget_and_returns_undetermined(self):
        code, lines = self.run_wait([(RUNS_ROUTE, None)] * 2, timeout=80)
        self.assertEqual(code, 3, lines)
        self.assertEqual(self.call_timeouts, [60, 5])
        self.assertEqual(self.sleeps, [15])
        self.assertEqual(self.now, 80)
        self.assertIn("could not determine the result (timed out after 80s)", lines[-1])
        self.assertNotIn("failed", lines[-1])

    def test_failed_or_cancelled_run_returns_failure_without_retry(self):
        for conclusion in ("failure", "cancelled"):
            with self.subTest(conclusion=conclusion):
                runs = json.dumps([{"workflow_runs": [dict(GREEN, conclusion=conclusion)]}])
                code, lines = self.run_wait([(RUNS_ROUTE, runs), (JOBS_ROUTE, '[{"jobs": []}]')])
                self.assertEqual(code, 1, lines)
                self.assertEqual(self.call_timeouts, [60, 60])
                self.assertEqual(self.sleeps, [])
                self.assertEqual(len(lines), 1)
                self.assertIn(f"CI run 7: {conclusion}", lines[0])

    def test_non_rate_limited_4xx_exhausts_only_three_retries(self):
        for status in (401, 403, 404):
            with self.subTest(status=status):
                error = http_error(status, '{"message":"This inventory is not accessible"}',
                                   "X-RateLimit-Remaining: 4999\r\n")
                code, lines = self.run_wait([(RUNS_ROUTE, error)] * 4)
                self.assertEqual(code, 3, lines)
                self.assertEqual(len(self.call_timeouts), 4)
                self.assertEqual(self.sleeps, [15, 30, 60])
                self.assertIn("could not determine the result after 4 GitHub client errors", lines[-1])
                self.assertIn(f"HTTP {status}", lines[-1])
                self.assertIn("This inventory is not accessible", lines[-1])

    def test_wait_reselects_run_after_jobs_error_and_follows_rerun(self):
        running_rerun = dict(GREEN, status="in_progress", conclusion=None, run_attempt=2)
        failed_rerun = dict(running_rerun, status="completed", conclusion="failure")
        running_jobs = [{"name": "Rust shard", "status": "in_progress", "conclusion": None}, *SLOW_JOBS]
        code, lines = self.run_wait([
            (RUNS_ROUTE, GREEN_RUNS), (JOBS_ROUTE, http_error(502, "Bad gateway")),
            (RUNS_ROUTE, json.dumps([{"workflow_runs": [running_rerun]}])),
            (JOBS_ROUTE, json.dumps([{"jobs": running_jobs}])),
            (RUNS_ROUTE, json.dumps([{"workflow_runs": [failed_rerun]}])), (JOBS_ROUTE, GREEN_JOBS),
        ])
        self.assertEqual(code, 1, lines)
        self.assertEqual(len(self.call_timeouts), 6)
        self.assertEqual(self.sleeps, [15, 10])
        self.assertIn("CI run 7: failure", lines[-1])

    def test_rate_limits_use_wait_budget_instead_of_client_error_limit(self):
        for error in (http_error(429, "Too many requests"),
                      http_error(403, "Forbidden", "X-RateLimit-Remaining: 0\r\n"),
                      http_error(403, "Forbidden", "Retry-After: 30\r\n"),
                      http_error(403, "You have exceeded a secondary rate limit")):
            with self.subTest(response=error.stdout):
                code, lines = self.run_wait([(RUNS_ROUTE, error)] * 5 +
                                            [(RUNS_ROUTE, GREEN_RUNS), (JOBS_ROUTE, GREEN_JOBS)])
                self.assertEqual(code, 0, lines)
                self.assertEqual(self.sleeps, [15, 30, 60, 60, 60])
                self.assertEqual(len(lines), 5)

    def test_wait_retries_transport_errors_and_malformed_inventories(self):
        network_error = gate.subprocess.CalledProcessError(1, "gh", stderr="dial tcp: connection reset by peer")
        jobs = '[HTTP/2.0 200 OK\n\r\n{"jobs": []}\n,HTTP/2.0 200 OK\n\r\n' + GREEN_JOBS[1:]
        code, lines = self.run_wait([
            (RUNS_ROUTE, network_error), (RUNS_ROUTE, "not JSON"), (RUNS_ROUTE, "[null]"),
            (RUNS_ROUTE, '{"workflow_runs": []}'), (RUNS_ROUTE, '[{"workflow_runs": [{}]}]'),
            (RUNS_ROUTE, GREEN_RUNS), (JOBS_ROUTE, jobs),
        ])
        self.assertEqual(code, 0, lines)
        self.assertEqual(self.sleeps, [15, 30, 60, 60, 60])
        self.assertEqual(len(lines), 5)
        self.assertIn("connection reset by peer", lines[0])
        self.assertIn("Invalid GitHub JSON", lines[1])
        for line in lines[2:]:
            self.assertIn("Invalid GitHub response", line)


class ReleaseEvidenceTests(unittest.TestCase):
    def verify(self, runs, native=()):
        def inventory(route, key, *, deadline=None):
            return runs if key == "workflow_runs" else SLOW_JOBS

        with patch.object(gate, "inventory", side_effect=inventory), \
                patch.object(gate, "native_workflows_for_branch", return_value=native) as selection:
            gate.verify_release(SHA, sleep=lambda seconds: None)
            selection.assert_called_once_with(SHA, GREEN["head_branch"])

    def test_release_requires_native_pushes_on_the_selected_slow_branch(self):
        fast = dict(GREEN, id=22, head_branch="master")
        native = (MACOS["name"], WINDOWS["name"])
        self.verify([GREEN, SMOKE, fast, MACOS, WINDOWS], native)
        for outcome in ({"conclusion": "failure"}, {"conclusion": "cancelled"},
                        {"status": "in_progress", "conclusion": None}):
            with self.subTest(outcome=outcome):
                with self.assertRaisesRegex(RuntimeError, r"CI \(Windows Rust\)"):
                    self.verify([GREEN, SMOKE, fast, MACOS, WINDOWS, dict(WINDOWS, id=23, **outcome)], native)
        with self.assertRaisesRegex(RuntimeError, r"CI \(Windows Rust\).*missing"):
            self.verify([GREEN, SMOKE, fast, MACOS, dict(WINDOWS, head_branch="master")], native)

    def test_green_check_run_survives_queued_push_and_in_progress_schedule(self):
        runs = [GREEN, SMOKE,
                dict(GREEN, id=9, head_branch="master", status="queued", conclusion=None),
                dict(GREEN, id=10, head_branch="master", event="schedule",
                     status="in_progress", conclusion=None),
                dict(SMOKE, id=11, status="queued", conclusion=None)]
        self.verify(runs)

    def test_completed_failure_vetoes_success_for_each_workflow_regardless_of_order(self):
        for workflow in (GREEN, SMOKE):
            for conclusion in ("failure", "timed_out", "startup_failure", "action_required", "stale"):
                for run_id in (1, 9):
                    with self.subTest(workflow=workflow["name"], conclusion=conclusion, run_id=run_id):
                        failed = dict(workflow, id=run_id, conclusion=conclusion)
                        name = "CI" if workflow is GREEN else "Smoke"
                        with self.assertRaisesRegex(RuntimeError, f"{name} for {SHA}: completed/{conclusion}"):
                            self.verify([GREEN, SMOKE, failed])

    def test_missing_smoke_run_refuses(self):
        with self.assertRaisesRegex(RuntimeError, f"Smoke for {SHA}: missing"):
            self.verify([GREEN])

    def test_only_cancelled_run_refuses(self):
        for workflow in (GREEN, SMOKE):
            with self.subTest(workflow=workflow["name"]):
                runs = [dict(run, conclusion="cancelled") if run is workflow else run
                        for run in (GREEN, SMOKE)]
                name = "CI" if workflow is GREEN else "Smoke"
                with self.assertRaisesRegex(RuntimeError, f"{name} for {SHA}: completed/cancelled"):
                    self.verify(runs)

    def test_cancelled_reruns_do_not_veto_success(self):
        self.verify([GREEN, SMOKE, dict(GREEN, id=9, conclusion="cancelled"),
                     dict(SMOKE, id=10, conclusion="cancelled")])

    def test_other_sha_runs_neither_veto_nor_certify(self):
        other_failures = [dict(run, id=int(run["id"]) + 10, head_sha="b" * 40, conclusion="failure")
                          for run in (GREEN, SMOKE)]
        self.verify([GREEN, SMOKE] + other_failures)
        with self.assertRaisesRegex(RuntimeError, f"Smoke for {SHA}: missing"):
            self.verify([GREEN, dict(SMOKE, head_sha="b" * 40)])


class ReleaseRetryTests(unittest.TestCase):
    """verify_release refreshes the shared inventory only for missing evidence."""

    def verify(self, replies):
        sleeps = []

        with patch.object(gate, "workflow_runs", side_effect=replies) as calls, \
                patch.object(gate, "inventory", return_value=SLOW_JOBS), \
                patch.object(gate, "native_workflows_for_branch", return_value=[]), \
                patch.dict(gate.os.environ, {}, clear=False):
            gate.os.environ.pop("CI_GATE_MISSING_RUN_RETRY_SECONDS", None)
            try:
                gate.verify_release(SHA, sleep=sleeps.append)
                error = None
            except RuntimeError as raised:
                error = raised
        return calls.call_count, sleeps, error

    def test_run_missing_on_first_lookup_and_green_on_second_passes(self):
        calls, sleeps, error = self.verify([[GREEN], [GREEN, SMOKE]])
        self.assertIsNone(error)
        self.assertEqual(calls, 2)
        self.assertEqual(sleeps, [15])

    def test_run_missing_every_time_refuses_after_the_retries(self):
        calls, sleeps, error = self.verify([[GREEN]] * 5)
        self.assertIsNotNone(error)
        self.assertIn(f"Smoke for {SHA}: missing, not completed/success", str(error))
        self.assertEqual(calls, 5)
        self.assertEqual(sleeps, [15] * 4)

    def test_present_but_unsuccessful_run_refuses_without_retry(self):
        for status, conclusion in (("completed", "failure"), ("completed", "cancelled"), ("in_progress", None)):
            with self.subTest(status=status, conclusion=conclusion):
                run = dict(GREEN, status=status, conclusion=conclusion)
                calls, sleeps, error = self.verify([[run, SMOKE]])
                self.assertIsNotNone(error)
                self.assertIn(f"CI for {SHA}: {status}/{conclusion}, not completed/success", str(error))
                self.assertEqual(calls, 1)
                self.assertEqual(sleeps, [])

    def test_release_refuses_skipped_missing_or_failed_slow_mode(self):
        for jobs in ([], SLOW_JOBS[:1], [dict(job, conclusion="failure") for job in SLOW_JOBS],
                     [dict(job, conclusion="skipped") for job in SLOW_JOBS]):
            with self.subTest(jobs=jobs), patch.object(gate, "workflow_runs", return_value=[GREEN, SMOKE]), \
                    patch.object(gate, "inventory", return_value=jobs):
                with self.assertRaisesRegex(RuntimeError, "required slow lane"):
                    gate.verify_release(SHA)


if __name__ == "__main__":
    unittest.main()
