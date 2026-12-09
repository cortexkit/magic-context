#!/usr/bin/env bash
set -euo pipefail

version="${1:?missing OpenCode version}"
shift

# SHA-256 of the opencode member of the official Linux x64 release tarball.
# No cache is shared with the baseline, musl, or dynamic latest installs.
digest=
if [[ "${RUNNER_OS:-}" == Linux && "${RUNNER_ARCH:-}" == X64 ]]; then
  case "$version" in
    1.18.30) digest=87bd160e053af86b5b409daabf71f8dc05bbc3a2a3a5f563f36011cdf706a999 ;;
    1.18.31) digest=f9dab32248695e9ebd56b16a1921798fd85112cf5a69c7dfd0cabc1e17be4a11 ;;
    1.18.32) digest=513f500a1a5ea1dc7d865547ac87b32a8936334e8d5abd5b3ff585c45a170080 ;;
  esac
fi
if [[ "${1:-}" == --cache-identity ]]; then
  [[ -n "$digest" ]]
  printf '%s\n' "$digest"
  exit
fi

export_path=false
if [[ "${1:-}" == --export-path ]]; then
  export_path=true
  shift
fi
export HOME="${CI_OPENCODE1_HOST_HOME:-$HOME}"
bin="$HOME/.opencode/bin"
publish_path() {
  if [[ "$export_path" == true && -n "${GITHUB_PATH:-}" ]]; then
    printf '%s\n' "$bin" >> "$GITHUB_PATH"
  fi
}
matches_pin() {
  local actual
  [[ -n "$digest" && -f "$1" && ! -L "$1" ]] || return 1
  actual=$(sha256sum "$1") || return 1
  [[ "${actual%% *}" == "$digest" ]]
}
cache_dir="${BUN_INSTALL_CACHE_DIR:-}"
if [[ "${1:-}" == --resume-after-first && "${CI_INSTALL_EXACT_CACHE_HIT:-}" == true && -n "$cache_dir" ]]; then
  if matches_pin "$cache_dir/opencode"; then
    install -D -m 755 "$cache_dir/opencode" "$bin/opencode"
    actual=$("$bin/opencode" --version)
    [[ "$actual" == "$version" ]]
    printf 'OpenCode 1 (%s): verified cached binary\n' "$actual"
    publish_path
    exit 0
  fi
  echo 'OpenCode 1 cache: binary missing or failed integrity check; retrying the upstream installer.' >&2
fi

# The upstream installer extracts into TMPDIR and then moves the binary into
# the home. Keep both on the same filesystem so that move is atomic.
mkdir -p "$HOME/.opencode"
scratch="$(mktemp -d "$HOME/.opencode/ci-install.XXXXXXXX")"
finished=0
# Remove the scratch folder on every exit, and never let an early exit that
# skipped the install read as success.
cleanup() {
    local status=$?
    trap - EXIT
    if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
        printf "%s\n" "$0: exited before successful completion" >&2
        status=1
    fi
    rm -rf -- "$scratch" || { if (( status == 0 )); then status=1; fi; }
    exit "$status"
}
trap cleanup EXIT
OPENCODE_VERSION="$version" TMPDIR="$scratch/attempt" GITHUB_ACTIONS=false \
  python3 scripts/ci/retry-install.py --label "OpenCode 1 ($version)" --timeout 120 \
    --no-retry-exit 64 \
    --reset "$scratch/attempt" "$@" -- bash -e -c 'mkdir -p "$TMPDIR"; exec bash tests/docker/install-opencode.sh'
if [[ "${1:-}" == --pause-after-first && -n "$cache_dir" ]] && matches_pin "$bin/opencode"; then
  install -D -m 755 "$bin/opencode" "$cache_dir/opencode"
fi
publish_path
finished=1
