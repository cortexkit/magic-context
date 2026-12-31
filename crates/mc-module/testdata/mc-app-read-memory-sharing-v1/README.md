# Memory sharing in the app: `memories.stats`

The `memory_sharing` member describes what this computer last observed; reading
it does not contact the hub. `waiting_changes` counts shared-memory changes
waiting on this computer, independently of the scope requested by the app.
`reason` is a code, not a sentence. Apps use it to explain the situation in the
person's language.

| Reply | State | Reason | What it means |
| --- | --- | --- | --- |
| [`on.json`](on.json) | `on` | None | Sharing is on. This also covers the move to the new shared-memory format while no changes wait. |
| [`disabled.json`](disabled.json) | `off` | `disabled` | Sharing is switched off. |
| [`not-set-up.json`](not-set-up.json) | `off` | `not_set_up` | This computer has no hub set up for sharing. |
| [`unreachable.json`](unreachable.json) | `waiting` | `unreachable` | This computer cannot reach the hub yet. An absent answer does not mean the hub needs an upgrade. |
| [`moving.json`](moving.json) | `waiting` | `moving` | The hub is being moved; changes stay on this computer while it moves. |
| [`changing-format.json`](changing-format.json) | `waiting` | `changing_format` | The hub is changing the shared-memory format. New changes wait while the computer catches up. |
| [`hub-outdated.json`](hub-outdated.json) | `waiting` | `hub_outdated` | The hub does not support the new shared-memory streams. Run `ck upgrade` on the hub's computer. |

`SHA256SUMS` pins the seven distinct replies. To record them again:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib --features memory-replica samples_of_memory_sharing_states
```
