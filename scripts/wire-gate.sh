#!/usr/bin/env bash
# Build the throwaway subc daemon and the mock runner, then run ck-mc's wire
# suite against them (crates/mc-module/tests/wire.rs). Building the daemon
# needs network once per daemon revision; the binary is kept under the target
# directory after that.
set -euo pipefail
cd "$(dirname "$0")/.."

# Build the stamp-test binary from the same checked workspace pin as native CI.
# An independent revision here can pass the wire suite against an older daemon.
pins="$(python3 scripts/cargo-lock-pins.py)"
DAEMON_REV="$(printf '%s\n' "$pins" | sed -n 's/^subc_revision=//p')"
[[ "$DAEMON_REV" =~ ^[0-9a-f]{40}$ ]] || { echo 'Missing or invalid daemon revision' >&2; exit 1; }

target_dir=$(cargo metadata --format-version 1 --no-deps --locked |
	python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
daemon_root="$target_dir/test-daemon/$DAEMON_REV"
if [ ! -x "$daemon_root/bin/ck-subc-under-test" ]; then
	CARGO_NET_OFFLINE=false cargo --config net.offline=false install --locked \
		--git https://github.com/cortexkit/subconscious --rev "$DAEMON_REV" \
		subc-core --features test-support --bin ck-subc-under-test --root "$daemon_root"
fi
cargo build --locked -p mc-mock-runner --bin ck-mock-runner
# The legacy import runner gate uses real production runner binaries. The
# ordinary wire suite can still run when they have not been staged.
runner_gate=()
if [ -z "${MC_TEST_THALAMUS_COMPANIONS:-}" ] || [ -z "${MC_TEST_THALAMUS_BIN:-}" ]; then
	echo 'Skipping real Thalamus import: set MC_TEST_THALAMUS_BIN and MC_TEST_THALAMUS_COMPANIONS.'
	runner_gate+=(--skip import_list_pages_from_real_thalamus)
fi
if [ -z "${MC_TEST_BROCA_BIN:-}" ] || [ -z "${MC_TEST_BROCA_DAEMON_BIN:-}" ] || [ -z "${MC_TEST_BROCA_CATALOG:-}" ]; then
	echo 'Skipping real Model Runner import: set MC_TEST_BROCA_BIN, MC_TEST_BROCA_DAEMON_BIN (0.58+) and MC_TEST_BROCA_CATALOG.'
	runner_gate+=(--skip import_list_pages_from_real_model_runner)
fi
# The rehearsal needs an operator-supplied database copy and staged binaries;
# the normal gate must remain confined to its throwaway stores.
MC_TEST_CK_SUBC_BIN="$daemon_root/bin/ck-subc-under-test" \
	MC_TEST_MOCK_RUNNER_BIN="$target_dir/debug/ck-mock-runner" \
	cargo test --locked -p mc-module --test wire --no-fail-fast -- --ignored --nocapture \
	--skip rehearsal_a_head_on_a_real_store ${runner_gate[@]+"${runner_gate[@]}"}
