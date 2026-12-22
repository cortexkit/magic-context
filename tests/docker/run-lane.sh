#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
zone=$(bun "$repo_root/packages/e2e-tests/src/host-time-zone.ts")
exec docker run --rm --platform linux/amd64 --env "TZ=$zone" "$@"
