# Session discard v1 samples

Each JSON file contains the request's `method` and `params`, plus `reply` for
a Response frame or `error` for an Error frame. The value in `reply` or `error`
is the full JSON body of that frame. Refusal bodies carry `code` and `message`,
and `detail` when present. Retry classes are documented in the session writer
contract; they are not sent on the wire.

The caller is the reserved `mc` module except in `07-cut-without-stream.json`,
where the caller is the reserved `broca` module.

| File | Scenario |
| --- | --- |
| [`01-empty.json`](01-empty.json) | The caller has never written a stream in this session. Discard succeeds with `floor: 0`. |
| [`02-populated.json`](02-populated.json) | After admitting `prefix`, the caller discards through its durable end at offset 6. |
| [`03-repeated.json`](03-repeated.json) | Repeating the discard without new bytes succeeds with the same floor. |
| [`04-read-below-floor.json`](04-read-below-floor.json) | Reading from offset 0 after the discard returns `below_floor` with `detail.floor: 6`. |
| [`05-admit-at-end.json`](05-admit-at-end.json) | Admitting `tail` at offset 6 after the discard continues at the old end, advancing the durable offset to 10. |
| [`06-cut-with-stream.json`](06-cut-with-stream.json) | An unreleased cut reserves this session. The caller has a stream and discard returns `trim_cut_reserved`. |
| [`07-cut-without-stream.json`](07-cut-without-stream.json) | The same cut is still unreleased, but this caller has no stream in the session. Discard is a no-op and succeeds with `floor: 0` before checking the cut. |
| [`08-lease-acquiring.json`](08-lease-acquiring.json) | The caller has a stream and history verification is pending. Discard returns `lease_acquiring`. |
| [`09-invalid-session-ref.json`](09-invalid-session-ref.json) | A malformed `sessionRef` is refused as `invalid_request` with `detail.field: "sessionRef"`. |

The `session_discard_contract_samples` test sends each request to the
`session-door` service handler and compares each sample byte for byte. To
intentionally update the files, run from the repository root in a writable checkout:

```sh
ENGRAM_UPDATE_SAMPLES=1 cargo test --locked -p engram-module --bin ck-engram session_discard_contract_samples
```
