# Wait-for-account reply examples

These are JSON `result` bodies from the real `ck-broca` service through the fixture SUBC daemon. The harness uses invented chats, prompts, accounts and provider replies; it contacts no live AI provider. The bodies are pretty-printed after decoding, not changed to fit an example schema. Timestamps, IDs and head digests belong to the fixture run.

| Files | RPC and moment |
|---|---|
| `send-pending-account_limit.json`, `send-pending-account_free.json`, `send-pending-concurrency_full.json`, `send-pending-routing_hold.json`, `send-pending-auth_required.json` | First `session.send` reply for each account-wait reason. A known next time is in `send_awaits.next_ms`; a renewable sign-in instead has `send_awaits.person.action: "sign_in"`. |
| `send-status-pending.json` | `session.send_status` while a send is still waiting. |
| `head-waiting.json`, `head-after-wait.json` | `session.head` with `waiting_send` set, and after the wait is gone. These snapshots are from different fixture chats. An absent `waiting_send` is not a field with a null value. |
| `send-status-not-delivered.json` | `session.send_status` when a queued send's run is refused before its first step. |
| `ordinary-transient-send-status.json`, `ordinary-transient-send-repeat.json`, `ordinary-transient-run-result.json` | Transient capacity refusal of an ordinary queued send. Status and repeated `session.send` return its undelivered receipt; `run.result` retains the transient `account_selection_refused` error and reset. |
| `ordinary-permanent-send-status.json`, `ordinary-permanent-send-repeat.json`, `ordinary-permanent-run-result.json` | Permanent Routing refusal of an ordinary queued send. Status and repeat return its undelivered receipt; `run.result` retains the permanent `account_selection_final` error. |

To capture these again with the repository's real Linux fixture environment, set `BROCA_TEST_HOOKS_WAIT_FOR_ACCOUNT_V1=1`, `BROCA_CONFORMANCE_CASE_PREFIX=wait_for_account_` and `BROCA_WAIT_FOR_ACCOUNT_SAMPLES` to an **absolute** output directory. With the required SUBC and vault fixtures enabled, run:

```sh
cargo nextest run --locked --no-tests=fail -p broca-module-serve \
  --features test-clock,test-hooks \
  -E 'binary(llm_runner_conformance) and (test(=ck_broca_passes_the_llm_runner_conformance_suite) | test(ordinary_queued_refusals_end_before_first_step_with_typed_run_errors))'
```
