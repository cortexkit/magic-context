#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; collect independent failures.
set -euo pipefail
source scripts/ci/checks.sh
check cortexkit-layout bash scripts/check-cortexkit-layout.sh
check docs-layout bash scripts/check-docs-layout.sh
check docs-layout-tests bash scripts/check-docs-layout.test.sh
check retired-session-name-self-test python3 scripts/check-retired-session-name.py --self-test
check retired-session-name python3 scripts/check-retired-session-name.py
check shell-exit-guards bash scripts/check-shell-exit-guards.sh
check shell-exit-guard-tests bash scripts/check-shell-exit-guards.test.sh
check file-sizes-self-test python3 -B scripts/check-file-sizes.py --self-test
check file-sizes python3 -B scripts/check-file-sizes.py
check module-layers-self-test python3 -B scripts/check-module-layers-test.py
check module-layers python3 -B scripts/check-module-layers.py
check ck-mc-test-support python3 -B scripts/check-ck-mc-test-support.py
check test-timing python3 scripts/check-test-timing.py
check test-timing-tests python3 scripts/check-test-timing.test.py -v
check cargo-pins-self-test python3 scripts/cargo-lock-pins.py --self-test
check nextest-inventory-self-test python3 scripts/check-nextest-inventory.py --self-test
check windows-nextest-inventory-tests python3 scripts/ci/rust-windows-lib-inventory.test.py
check artifact-wait-self-test python3 scripts/wait-ci-artifact.py --self-test
check artifact-download-self-test python3 scripts/download-ci-artifact.py --self-test
# The two files below are named with a leading `./` on purpose. `bun test <text>`
# treats a plain argument as a filter and runs every test file whose path
# contains it, so a copy of the repository under `target/` (workers and gates
# make such copies) was collected too and failed for reasons of its own. A
# path that starts with `./` names exactly one file.
check artifact-workflow-contracts bun test ./scripts/ci-artifact-workflow.test.ts
check packed-audit-tests bun test ./scripts/audit-packed-packages.test.ts
check install-retry-tests python3 scripts/ci/retry-install.test.py -v
check host-install-tests python3 scripts/ci/host-install.test.py -v
check docker-npm-install-retry-tests python3 tests/docker/npm-install-retry.test.py -v
check docker-base-image-pull-tests bash scripts/ci/pull-base-image.test.sh
check dashboard-apt-tests python3 scripts/ci/rust-dashboard-install-linux-dependencies.test.py -v
check unit-shard-runner-tests python3 -B scripts/ci/run-unit-shard.test.py -v
check opencode-installer-tests python3 tests/docker/install-opencode.test.py
check opencode-docker-lane-tests python3 tests/docker/test-opencode-lane.test.py -v
check pi-tokenizer-docker-lane-tests python3 tests/docker/test-pi-tokenizer-lane.test.py -v
check ci-evidence-tests timeout 180s python3 scripts/ci-gate.test.py -v
check release-tests timeout 180s python3 scripts/release.test.py -v
check ck-mc-release-tests timeout 180s python3 scripts/ck-mc-release.test.py -v
check placement-script-tests timeout 180s python3 scripts/place-ck-mc.test.py -v
check cargo-path-dependencies timeout 180s python3 scripts/check-cargo-path-dependencies.py
check cargo-path-self-test timeout 180s python3 scripts/check-cargo-path-dependencies.py --self-test
check golden-checker-tests python3 scripts/check-goldens.test.py -v
check mode-manifest bun packages/e2e-tests/scripts/validate-mode-manifest.ts
check gate-tests bash -c 'cd packages/e2e-tests && bun test ../../scripts/gate.test.ts ../../scripts/gate-tools.test.ts'
check shard-contracts bash -c 'cd packages/e2e-tests && bun test scripts/validate-mode-manifest.test.ts scripts/known-oc2-failures.test.ts scripts/select-rust-shard.test.ts scripts/select-host-shard.test.ts scripts/select-unit-shard.test.ts scripts/ci-workflow.test.ts scripts/run-slow-unit-tests.test.ts scripts/test-db-guard.test.ts'
check e2e-harness-tests bash -c 'cd packages/e2e-tests && bun test \
    scripts/check-rust-prerequisites.test.ts \
    scripts/tool-sweep-concurrency-gate.test.ts \
    src/contention-turn-outcome.test.ts \
    src/day-change.test.ts \
    src/harness.test.ts \
    src/host-exit.test.ts \
    src/host-open-files.test.ts \
    src/host-test.test.ts \
    src/live-providers/calibrate.test.ts \
    src/live-providers/recorder.test.ts \
    src/live-providers/thinking-matrix.test.ts \
    src/live-providers/trim-only.test.ts \
    src/live-providers/wire.test.ts \
    src/mid-turn-prefix-ab.test.ts \
    src/mock-provider/historian-protocol.test.ts \
    src/mock-provider/server.test.ts \
    src/mock-routing.test.ts \
    src/opencode-runner/offline-boot.test.ts \
    src/opencode-runner/spawn.test.ts \
    src/opencode2-runner/cli-resolution.test.ts \
    src/opencode2-runner/client-transport.test.ts \
    src/opencode2-runner/open-file-inventory.test.ts \
    src/opencode2-runner/opencode1-prompt-diagnostics.test.ts \
    src/opencode2-runner/plugin-activation.test.ts \
    src/opencode2-runner/schema-guard.test.ts \
    src/pi-harness.test.ts \
    src/pi-runner/rpc-client.test.ts \
    src/repro/prefill-tail-repro.test.ts \
    src/rust-pass-observation.test.ts \
    src/rust-runner/executable-staging.test.ts \
    src/rust-runner/hermetic-subc.test.ts \
    src/temp-dir.test.ts \
    src/test-db.test.ts \
    src/transform-decision-turn.test.ts \
    src/write-json-atomically.test.ts'
check slow-unit-inventory bash -c 'cd packages/e2e-tests && bun scripts/run-slow-unit-tests.ts --dry-run'
# doctor --issue keeps a log line's wording only when the line matches a template
# generated from source, so a new or edited plugin/Pi log call must regenerate
# them (bun packages/cli/scripts/generate-issue-log-templates.ts). Run it here so
# a change outside packages/cli can't miss it.
check issue-log-templates bash -c 'cd packages/cli && bun test src/lib/issue-log-templates.test.ts'
exit "$status"
