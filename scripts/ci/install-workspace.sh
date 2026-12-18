#!/usr/bin/env bash
set -euo pipefail

# Keep the workspace install and its registry cache intact between attempts.
python=python3
seconds=120
if [[ "${RUNNER_OS:-}" == Windows ]]; then
  # Dashboard installs take 125–164s on x64 and 179–286s on ARM64,
  # compared with 15–50s on Linux and macOS.
  python=python
  seconds=480
fi
retry_options=()
case "${1:-}" in
  --pause-after-first) retry_options=("$1" "$2"); shift 2 ;;
  --resume-after-first) retry_options=("$1"); shift ;;
esac
# macOS runners run Bash 3.2, where an empty array under `set -u` counts as
# unbound, so expand it only when it has elements.
exec "$python" scripts/ci/retry-install.py --label 'workspace dependencies' --timeout "$seconds" \
  ${retry_options[@]+"${retry_options[@]}"} -- bun install "$@"
