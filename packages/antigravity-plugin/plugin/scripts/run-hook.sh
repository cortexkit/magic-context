#!/usr/bin/env bash
set -euo pipefail

# Fast recursion guard for hidden historian/dreamer subagents.
if [[ "${MAGIC_CONTEXT_SUBAGENT:-}" == "1" ]]; then
  printf '{}\n'
  exit 0
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PLUGIN_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

find_bun() {
  if command -v bun >/dev/null 2>&1; then
    command -v bun
    return 0
  fi
  for candidate in "$HOME/.bun/bin/bun" "/opt/homebrew/bin/bun" "/usr/local/bin/bun"; do
    if [[ -x "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

BUN_BIN="$(find_bun || true)"
if [[ -z "$BUN_BIN" ]]; then
  printf '{}\n'
  exit 0
fi

exec "$BUN_BIN" "$PLUGIN_DIR/dist/hook-runner.js" "${1:-}"
