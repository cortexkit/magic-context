#!/usr/bin/env bash
set -euo pipefail

# Do not overwrite the npm used to start the next attempt.
prefix="$RUNNER_TEMP/publishing-npm"
python3 scripts/ci/retry-install.py --label 'publishing npm' --timeout 60 \
  --reset "$prefix" -- npm install --prefix "$prefix" -g npm@latest
printf '%s\n' "$prefix/bin" >> "$GITHUB_PATH"
