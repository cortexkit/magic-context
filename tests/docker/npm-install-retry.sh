#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "usage: npm-install-retry LABEL (NODE_MODULES_DIR | --global-package NAME) [CHECK [ARG...]] -- NPM_INSTALL_ARGS..." >&2
    exit 64
}

fail() {
    local noun=attempts
    if (( attempt == 1 )); then noun=attempt; fi
    printf '%s failed after %s %s (%s); last attempt took %ss\n' "$label" "$attempt" "$noun" "$1" "$duration" >&2
    exit "$status"
}

(( $# >= 4 )) || usage
label=$1
shift
global_package=
if [[ $1 == --global-package ]]; then
    (( $# >= 4 )) || usage
    global_package=$2
    [[ $global_package =~ ^(@[a-z0-9_-]+/)?[a-z0-9_-][a-z0-9_.-]*$ ]] || usage
    shift 2
else
    reset_dir=$1
    [[ $reset_dir == */node_modules ]] || usage
    shift
fi

check=()
while (( $# )) && [[ $1 != -- ]]; do
    check+=("$1")
    shift
done
(( $# >= 2 )) || usage
shift

attempt_timeout=${NPM_INSTALL_ATTEMPT_SECONDS:-120}
kill_grace=${NPM_INSTALL_KILL_GRACE_SECONDS:-5}
[[ $attempt_timeout =~ ^[1-9][0-9]*$ && $kill_grace =~ ^[1-9][0-9]*$ ]] || usage

scratch=$(mktemp -d)
finished=0
trap 'status=$?
if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
    printf "%s\n" "$0: exited before successful completion" >&2
    status=1
fi
rm -rf -- "$scratch" || { cleanup_status=$?; [ "$status" -ne 0 ] || status=$cleanup_status; }
exit "$status"' EXIT
log=$scratch/output
checking=$scratch/checking

for attempt in 1 2 3; do
    rm -f -- "$checking"
    started=$SECONDS
    # Short npm backoffs absorb a dropped request in seconds. The outer timeout
    # bounds a stalled install, so the helper can retry the whole install.
    # shellcheck disable=SC2016
    timeout --kill-after="${kill_grace}s" "${attempt_timeout}s" bash -c '
        checking=$1
        shift
        check=()
        while [[ $1 != -- ]]; do check+=("$1"); shift; done
        shift
        npm install --fetch-timeout=60000 --fetch-retries=2 --fetch-retry-mintimeout=2000 \
            --fetch-retry-maxtimeout=10000 --color=false "$@" || exit "$?"
        if (( ${#check[@]} )); then
            : > "$checking"
            exec "${check[@]}"
        fi
    ' npm-install-retry "$checking" "${check[@]}" -- "$@" >"$log" 2>&1 &
    pid=$!
    status=0
    wait "$pid" || status=$?
    duration=$((SECONDS - started))
    if (( status != 0 )); then
        # If npm exits on TERM before its children do, timeout can exit before
        # its kill grace elapses. Stop stragglers before touching the install tree.
        kill -KILL -- "-$pid" 2>/dev/null || true
    fi
    cat "$log" >&2
    if (( status == 0 )); then
        printf '%s: attempt %s/3 succeeded in %ss\n' "$label" "$attempt" "$duration"
        finished=1
        exit 0
    fi

    retry=true
    # Network blips clear in a few seconds. A tarball 404 overrides this below.
    pause=$((attempt * 2))
    if (( status == 124 || status == 137 )); then
        reason="timeout after ${attempt_timeout}s"
    elif [[ -e $checking ]]; then
        reason="post-install check exited $status"
    else
        # npm 9 prints "npm ERR!"; newer npm prints "npm error". Unknown
        # failures are not evidence of a transient network problem.
        code=$(sed -nE 's/^npm (ERR!|error) code ([[:alnum:]_]+)[[:space:]]*$/\2/p' "$log" | tail -n 1)
        reason=${code:-"npm exited $status"}
        case $code in
            ECONNRESET|ECONNREFUSED|ECONNABORTED|ETIMEDOUT|ERR_SOCKET_TIMEOUT|ENETUNREACH|EHOSTUNREACH|EAI_AGAIN|ENOTFOUND|EPIPE|E408|E429|E5[0-9][0-9]) ;;
            E404)
                # A publish can list a version before the registry serves its
                # tarball. npm's 404 then names that tarball
                # (registry.npmjs.org/<name>/-/<file>.tgz, scopes included).
                # A missing package or version has no such URL, and waiting
                # will not create it.
                if grep -Eq 'registry\.npmjs\.org/(@[^/[:space:]]+/)?[^/[:space:]]+/-/[^/[:space:]]+\.tgz' "$log"; then
                    # Between attempts, not inside the per-attempt timeout.
                    # Propagation has taken a couple of minutes, so wait 60s
                    # then 120s. Other failures keep the short backoff.
                    pause=$((attempt * 60))
                else
                    retry=false
                fi
                ;;
            *) retry=false ;;
        esac
    fi

    if (( attempt == 3 )) || [[ $retry == false ]]; then fail "$reason"; fi

    # Only the disposable install tree can be partially written. Keep npm's
    # content-addressed cache and leave other global packages alone.
    if [[ -n $global_package ]]; then
        if ! root=$(timeout --kill-after="${kill_grace}s" "${attempt_timeout}s" npm root --global) || [[ $root != /*/node_modules ]]; then
            fail "$reason; could not locate global node_modules"
        fi
        reset_dir=$root/$global_package
    fi
    rm -rf -- "$reset_dir" || fail "$reason; could not clean $reset_dir"
    printf '%s: attempt %s/3 failed (%s) in %ss; retrying\n' "$label" "$attempt" "$reason" "$duration" >&2
    sleep "$pause"
done
