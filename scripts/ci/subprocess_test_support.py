"""Readiness handshakes for tests of real subprocess timeouts."""

import importlib.util
from pathlib import Path
import subprocess
import sys
import time


WATCHDOG_SECONDS = 30
READY = Path("child-ready")


def load_helper(path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    assert spec is not None and spec.loader is not None
    helper = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(helper)
    return helper


def start_ready_child(command, *args, popen=subprocess.Popen, **kwargs):
    """The stub renames its marker after setting up the state under test."""
    READY.unlink(missing_ok=True)
    child = popen(command, *args, **kwargs)
    deadline = time.monotonic() + WATCHDOG_SECONDS
    try:
        while True:
            try:
                return child, READY.read_text()
            except FileNotFoundError:
                if child.poll() is not None and not READY.exists():
                    raise AssertionError(f"stub {child.pid} exited without its readiness marker")
                if time.monotonic() >= deadline:
                    raise AssertionError(f"watchdog waiting for stub {child.pid} readiness marker")
                time.sleep(0.01)
    except BaseException:
        child.kill()
        child.wait(timeout=WATCHDOG_SECONDS)
        raise


def helper_args(path):
    sys.argv = [str(path), *sys.argv[2:]]
