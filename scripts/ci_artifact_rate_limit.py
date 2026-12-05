"""Bounded GitHub Actions artifact API backoff, shared by wait and download."""

import json
import math
import random
from datetime import datetime, timezone
from http.client import IncompleteRead
from urllib.error import HTTPError


QUEUE_ALLOWANCE_SECONDS = 30 * 60
DEFAULT_MAX_WAIT_MINUTES = 10 + QUEUE_ALLOWANCE_SECONDS // 60


class RateLimitBeyondCap(RuntimeError):
    pass


def _header_integer(headers, name):
    value = headers.get(name, "").strip() if headers is not None else ""
    return int(value) if 0 < len(value) <= 16 and value.isascii() and value.isdecimal() else None


def rate_limit(error, now, fallback_delay):
    # GitHub requires waiting for Retry-After or for a depleted primary window
    # to reset. With neither timing header, a secondary limit needs >=60s backoff.
    # https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api#exceeding-the-rate-limit
    if not isinstance(error, HTTPError) or error.code not in (403, 429):
        return None
    retry_after = _header_integer(error.headers, "retry-after")
    reset = (_header_integer(error.headers, "x-ratelimit-reset")
             if _header_integer(error.headers, "x-ratelimit-remaining") == 0 else None)
    if retry_after is not None and (reset is None or now + retry_after >= reset):
        return "secondary", retry_after
    if reset is not None:
        return "primary", max(0, reset - now)
    if error.fp is not None:
        try:
            body = json.loads(error.read(8192))
        except (ValueError, OSError, IncompleteRead):
            return None
        message = body.get("message") if isinstance(body, dict) else None
        if isinstance(message, str):
            message = message.lower()
            if message.startswith("api rate limit exceeded"):
                return "primary", fallback_delay
            if message.startswith("you have exceeded a secondary rate limit"):
                return "secondary", fallback_delay
    return None


def wait_out_rate_limit(limit, deadline, label, clock, wall_clock, pause, log, uniform=random.uniform):
    kind, delay = limit
    remaining = deadline - clock()
    # A reset at the deadline also leaves no time for another request.
    if delay >= remaining:
        minutes = math.ceil(delay / 60)
        unit = "minute" if minutes == 1 else "minutes"
        raise RateLimitBeyondCap(
            f"{label}: {kind} rate limit resets in {minutes} {unit}, "
            "beyond this job's wait cap"
        )
    # Leave room to retry even if the remaining cap trims the jitter.
    wait = delay + min(uniform(0.5, 5), (remaining - delay) / 2)
    until = datetime.fromtimestamp(wall_clock() + wait, timezone.utc).isoformat(timespec="seconds")
    log(f"{label}: waiting for {kind} rate limit until {until}")
    pause(wait)
