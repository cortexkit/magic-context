#!/usr/bin/env bash
# Source with logs set to record bounded commands and the disposable home audit.
source "$(dirname -- "${BASH_SOURCE[0]}")/rust-windows-home.sh"
mkdir -p "$logs"
printf 'command\texit\tseconds\toutcome\n' > "$logs/results.tsv"
status=0

record() {
    local label=$1 output start rc outcome
    shift
    output=$logs/$label.log
    start=$SECONDS
    printf '+ %s\n' "$*" > "$output"
    rc=0
    "$@" >> "$output" 2>&1 || rc=$?
    if [[ $label == probe-* && $rc == 0 ]] && ! grep -Eq '^running 1 test[[:space:]]*$' "$output"; then
        printf 'Expected exactly one test for %s.\n' "$label" >> "$output"
        rc=125
    fi
    outcome=passed
    if (( rc != 0 )); then outcome=failed; fi
    # A command killed for another reason can also exit 137. Check timeout's
    # signal diagnostic before counting it as a timeout.
    if (( rc == 124 )) || { (( rc == 137 )) && grep -Fq 'timeout: sending signal ' "$output"; }; then
        outcome=timeout
    fi
    printf '%s\t%s\t%s\t%s\n' "$label" "$rc" "$((SECONDS - start))" "$outcome" >> "$logs/results.tsv"
    printf '%s: %s (exit %s in %ss; %s)\n' "$label" "$outcome" "$rc" "$((SECONDS - start))" "$output"
    if (( rc != 0 )); then status=1; fi
    if [ -n "$home" ]; then windows_home_after_command "$label"; fi
}

bounded() {
    LC_ALL=C timeout --verbose --kill-after=30s "$@"
}

toolchain() {
    local version
    version=$(bounded 2m rustc -vV) || return
    printf '%s\n' "$version"
    bounded 2m cargo -Vv || return
    if ! grep -Fxq "host: $MC_WINDOWS_TARGET" <<< "${version//$'\r'/}"; then
        printf 'Expected native Rust host: %s\n' "$MC_WINDOWS_TARGET" >&2
        return 1
    fi
}

windows_features() {
    case "$1" in
        default) features=() ;;
        live) features=(--features "agent-data,managed-settings,memory-replica") ;;
        *) printf 'Expected default or live feature set, got %s.\n' "$1" >&2; return 2 ;;
    esac
}
