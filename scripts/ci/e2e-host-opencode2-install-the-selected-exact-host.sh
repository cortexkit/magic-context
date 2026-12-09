#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
version="${1:?missing workflow argument}"
shift
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  printf 'Expected an exact OpenCode 2 version, got: %s\n' "$version" >&2
  exit 1
fi
host="$RUNNER_TEMP/oc2-host"
mkdir -p "$host"
cp "scripts/ci/host-locks/oc2-$version.lock" "$host/bun.lock"
linker=()
case "$version" in
  2.0.*|2.1.0)
    # These hosts use the schema packages already pinned in the workspace.
    printf '{"private":true,"dependencies":{"@opencode/cli":"%s"},"trustedDependencies":["@opencode/cli"]}\n' "$version" > "$host/package.json"
    ;;
  *)
    # The guard must use the selected host's schema, not a pinned older one.
    printf '{"private":true,"dependencies":{"@opencode/cli":"%s","@opencode/ai":"%s"},"trustedDependencies":["@opencode/cli"]}\n' "$version" "$version" > "$host/package.json"
    linker=(--linker=hoisted)
    ;;
esac
# Restart postinstall in a clean tree without discarding Bun's package cache.
python3 scripts/ci/retry-install.py --label "OpenCode 2 ($version)" --timeout 60 \
  --reset "$host/node_modules" "$@" -- bun install --cwd "$host" --frozen-lockfile "${linker[@]}"
selected="$host/node_modules/@opencode/cli/bin/opencode.exe"
# A successful install is not enough if Bun left the publisher's stub in place.
MC_E2E_OPENCODE2_CLI="$selected" MC_E2E_OPENCODE2_VERSION="$version" \
  bash scripts/ci/e2e-host-opencode2-verify-the-ga-host-binary.sh
if ((${#linker[@]})); then
  printf 'MC_E2E_OPENCODE2_AI_ROOT=%s\n' "$host" >> "$GITHUB_ENV"
fi
printf 'MC_E2E_OPENCODE2_CLI=%s\n' "$selected" >> "$GITHUB_ENV"
