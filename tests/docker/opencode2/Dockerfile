# Magic Context — exact OpenCode 2.0.22 and 2.1.0 end-to-end image lanes.
#
# Local/CI command (the wrapper builds the exact plugin artifact first):
#   tests/docker/opencode2/run.sh
FROM debian:bookworm-slim
ARG OPENCODE2_VERSION=2.0.22
ENV OPENCODE2_VERSION=${OPENCODE2_VERSION}

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y \
    ca-certificates \
    curl \
    git \
    nodejs \
    npm \
    sqlite3 \
    unzip \
    util-linux \
    && rm -rf /var/lib/apt/lists/*

# The installer downloads a release asset from GitHub, which now and then
# answers 5xx for a minute. Try again a few times before failing the build.
# A failed download of the installer itself leaves the pipe's exit status at
# zero, so success also needs the binary to be there.
RUN for attempt in 1 2 3 4 5; do \
        if curl -fsSL https://bun.sh/install | bash && [ -x "$HOME/.bun/bin/bun" ]; then break; fi; \
        if [ "$attempt" = 5 ]; then echo "bun install failed 5 times" >&2; exit 1; fi; \
        sleep $((attempt * 20)); \
    done
ENV PATH="/root/.bun/bin:/test/host/node_modules/.bin:$PATH"

# The wrapper and native Linux binary are both explicit exact pins. Installing
# @opencode/client only equips the lane driver; product code never imports it.
COPY --chmod=0755 tests/docker/npm-install-retry.sh /usr/local/bin/npm-install-retry
RUN mkdir -p /test/host && npm-install-retry "OpenCode ${OPENCODE2_VERSION} host" /test/host/node_modules \
    sh -c 'test -f /test/host/node_modules/@opencode/client/package.json && exec opencode2 --version' -- \
    --prefix /test/host --no-audit --no-fund \
    @opencode/cli@${OPENCODE2_VERSION} \
    @opencode/cli-linux-x64@${OPENCODE2_VERSION} \
    @opencode/client@${OPENCODE2_VERSION}

# Reconstruct the files npm publishes. The Docker build consumes the locally
# built dist plus the raw TUI sources rather than the registry release.
RUN mkdir -p /test/mc-package/src/features/magic-context/dreamer
COPY packages/plugin/package.json packages/plugin/index.js /test/mc-package/
COPY packages/plugin/dist/ /test/mc-package/dist/
COPY packages/plugin/src/tui/ /test/mc-package/src/tui/
COPY packages/plugin/src/tui-compiled/ /test/mc-package/src/tui-compiled/
COPY packages/plugin/src/v2/tui/ /test/mc-package/src/v2/tui/
COPY packages/plugin/src/shared/ /test/mc-package/src/shared/
COPY packages/plugin/src/config/ /test/mc-package/src/config/
COPY packages/plugin/src/agents/ /test/mc-package/src/agents/
COPY packages/plugin/src/features/magic-context/dreamer/cron.ts /test/mc-package/src/features/magic-context/dreamer/cron.ts
COPY packages/plugin/src/features/magic-context/dreamer/task-registry.ts /test/mc-package/src/features/magic-context/dreamer/task-registry.ts

RUN cd /test/mc-package \
    && npm pack --ignore-scripts --silent > /test/plugin-tarball-name \
    && mkdir -p /test/mc-install \
    && npm-install-retry "OpenCode 2 plugin tarball" /test/mc-install/node_modules \
        test -f /test/mc-install/node_modules/@cortexkit/opencode-magic-context/dist/v2/server.js -- \
        --prefix /test/mc-install --no-audit --no-fund \
        "/test/mc-package/$(cat /test/plugin-tarball-name)"

COPY packages/e2e-tests/src/opencode2-runner/plugin-activation.ts /test/plugin-activation.ts
COPY tests/docker/opencode2/lane.mjs /test/lane.mjs
COPY tests/docker/opencode2/test-opencode2-e2e.sh /test/test-opencode2-e2e.sh
RUN chmod +x /test/test-opencode2-e2e.sh \
    && git config --global user.email "test@cortexkit.local" \
    && git config --global user.name "Magic Context CI" \
    && mkdir -p /test/project \
    && cd /test/project \
    && git init -q \
    && printf '{"name":"opencode2-e2e","private":true}\n' > package.json \
    && git add package.json \
    && git commit -q -m init

WORKDIR /test/project
ENTRYPOINT ["/test/test-opencode2-e2e.sh"]
