#!/usr/bin/env bash
# Build the throwaway subc daemon and the mock runner, then run ck-mc's wire
# suite against them (crates/mc-module/tests/wire.rs). Building the daemon
# needs network once per daemon revision; the binary is kept under the target
# directory after that.
set -euo pipefail
cd "$(dirname "$0")/.."

# The daemon the fleet runs, built with its test-support binary for the stamp tests.
# Bump it together with the subc crates.
DAEMON_REV=d15ee6aa72a32517ffb021e1a6b51ced184ede96

target_dir=$(cargo metadata --format-version 1 --no-deps --locked |
	python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
daemon_root="$target_dir/test-daemon/$DAEMON_REV"
if [ ! -x "$daemon_root/bin/ck-subc-under-test" ]; then
	CARGO_NET_OFFLINE=false cargo --config net.offline=false install --locked \
		--git https://github.com/cortexkit/subconscious --rev "$DAEMON_REV" \
		subc-core --features test-support --bin ck-subc-under-test --root "$daemon_root"
fi
cargo build --locked -p mc-mock-runner --bin ck-mock-runner
# The rehearsal needs an operator-supplied database copy and staged binaries;
# the normal gate must remain confined to its throwaway stores.
MC_TEST_CK_SUBC_BIN="$daemon_root/bin/ck-subc-under-test" \
	MC_TEST_MOCK_RUNNER_BIN="$target_dir/debug/ck-mock-runner" \
	cargo test --locked -p mc-module --test wire --no-fail-fast -- --ignored --nocapture \
	--skip rehearsal_a_head_on_a_real_store
