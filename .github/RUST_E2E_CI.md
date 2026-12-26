# Native Rust tests in CI

The OpenCode plugin no longer sends the complete message array to Rust for
compaction. The plugin-to-daemon E2E suite for that path and its separate local
release invocation are retired. The plugin host suites still run in CI and in
the local plugin release gate.

The runner-hosted `mc-module` is still tested. [CI](workflows/ci.yml) and the
[plugin release workflow](workflows/release.yml) run native library tests,
integration scenarios and daemon wire tests. The push and release workflows
build `ck-subc` from the locked `subconscious` revision; the scheduled CI build
also probes upstream HEAD for drift.

`scripts/release.sh <version> --ci-gate=<sha>` reuses successful CI and Smoke
results for the exact release commit. It still checks the publish artifacts
and verifies that the generated schema and reference seeds are current.
