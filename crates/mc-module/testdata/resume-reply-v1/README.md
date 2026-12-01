# Runner replies during a restart pause

Recorded on the Linux build server from the runner's restart fixture, not assembled by hand. The fixture lets the original `session.send` with `send_id: "repeated-send"` reach its host, records the host cut, and parks the session. It then repeats the identical `session.send` and calls `run.status` with the original reply's `run_id`. Each file contains the JSON reply body, formatted with indentation and a final newline. The fixture supplies the clock value `1000000`.

The capture used runner behavior from `8ec26090217b5c1e5f2104934624ee409085317c` and the opt-in recorder committed in `b6d96551d0e3c5426157d4c8d176247adf448f84`.

The repeated send names the original run and reports `state: "paused"` with `pause_reason: "restart"` (llm-runner section 9: a paused send reply names its reason `pause_reason`, never `reason`) rather than a new pending send. The `run.status` reply has `state: "paused"`, `reason: "restart"` and the runner's `awaits` record.

Recorded again on 1 Dec 2026 from the commit that fixed the member name (de41c8b10); the first recording used `reason` on the send reply. `run-status.json` is unchanged.

To record again from this checkout on Linux:

```bash
dir="$PWD/.cortexkit/internal-docs/research/resume-reply-samples"
THALAMUS_TEST_RESTART_REPLY_SAMPLES_DIR="$dir" cargo test --locked \
  -p thalamus-harness-module --features test-support --lib \
  runner::restart::tests::a_repeated_send_reports_the_parked_restart_wait_and_can_be_cancelled -- --exact
(cd "$dir" && sha256sum session-send.json run-status.json > SHA256SUMS && sha256sum -c SHA256SUMS)
```
