#!/usr/bin/env bash
# Source this helper and call it in a subshell or background job: exec keeps the
# launch PID usable for cleanup and confines these settings to the host command.
opencode1_offline() {
    local key
    while IFS= read -r key; do
        if [[ ${key,,} == npm_config_offline ]]; then unset "$key"; fi
    done < <(compgen -e)
    # OpenCode 1 waits for its own npm dependency even with a file: plugin.
    # A missing cache entry must fail fast; the fixture supplies the mock model.
    export npm_config_offline=true OPENCODE_DISABLE_MODELS_FETCH=1
    exec "$@"
}
