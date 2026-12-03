#!/usr/bin/env bash

check_pi_tokenizer() {
    local plugin_log="$1" warning
    if [[ ! -f "$plugin_log" ]]; then
        printf 'plugin log not found at %s\n' "$plugin_log" >&2
        return 1
    fi
    # packages/plugin/src/hooks/magic-context/read-session-formatting.ts: warnTokenizerFallback log line.
    if warning=$(grep -Fm1 -- 'ai-tokenizer is unavailable' "$plugin_log"); then
        printf '%s\n' "$warning" >&2
        return 1
    else
        case $? in
            1) return 0 ;; # No fallback warning, not a grep error.
            *) printf 'plugin log is not readable at %s\n' "$plugin_log" >&2; return 1 ;;
        esac
    fi
}
