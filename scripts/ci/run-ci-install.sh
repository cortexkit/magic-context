#!/usr/bin/env bash
# The local gate runs the same installers, without the GitHub cache phases.
set -euo pipefail
installer="${1:?missing installer}"
version="${2-}"
shift 2
if [[ "${1:-}" == --cache-identity ]]; then
  if [[ "$installer" == oc2-default ]]; then
    version=$(bash scripts/ci/prepare-default-opencode2.sh --version)
  fi
  case "$installer" in
    workspace)
      [[ -n "${LOCK_HASH:-}" ]]
      bun_version=$(bun --version)
      [[ -n "$bun_version" ]]
      printf '%s-%s\n' "$bun_version" "$LOCK_HASH"
      ;;
    oc2|oc2-default|omp)
      [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
      lock="scripts/ci/host-locks/${installer%-default}-$version.lock"
      digest=$(sha256sum "$lock")
      bun_version=$(bun --version)
      [[ -n "$bun_version" ]]
      printf '%s-%s-%s\n' "$bun_version" "$version" "${digest%% *}"
      ;;
    oc1)
      digest=$(bash scripts/ci/install-opencode1.sh "$version" --cache-identity)
      printf '%s-%s\n' "$version" "$digest"
      ;;
    *) exit 2 ;;
  esac
  exit
fi

case "$installer" in
  workspace) exec bash scripts/ci/install-workspace.sh "$@" --frozen-lockfile ;;
  oc2) exec bash scripts/ci/e2e-host-opencode2-install-the-selected-exact-host.sh "$version" "$@" ;;
  oc2-default) exec bash scripts/ci/prepare-default-opencode2.sh "$@" ;;
  omp) exec bash scripts/ci/e2e-host-omp-install-the-selected-exact-host.sh "$version" "$@" ;;
  oc1) exec bash scripts/ci/install-opencode1.sh "$version" --export-path "$@" ;;
  *) printf 'Unknown CI installer: %s\n' "$installer" >&2; exit 2 ;;
esac
