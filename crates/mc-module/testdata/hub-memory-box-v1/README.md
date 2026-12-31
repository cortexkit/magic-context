# Hub memory box v1 samples

`cases.jsonl` records `ckbus.hub_memory` requests and replies from the ck-bus
handler. The test scripts the hub's view, JetStream replies, and the caller's
principal. The fake mailbox has a fixed creation time so the recording is
reproducible. Success replies keep their `result` envelope. Handler refusals
are recorded with their `code`, `message`, and optional `detail` under `error`.
See [the operation](../../docs/ck-bus.md#shared-memory-change-over).

To record the samples again from the repository root:

```sh
CK_RECORD_HUB_MEMORY_BOX=1 cargo nextest run -p ck-bus --features test-support --bin ck-bus -E 'test(hub_memory_wire_samples)'
(cd vectors/hub-memory-box-v1 && sha256sum README.md cases.jsonl > SHA256SUMS)
```
