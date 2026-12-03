# mc-app-read-samples-v26

`session_data.read` adds `memory_packs` to the `meta` row.
`memories.stats` adds it to the result for a project owner, not for a
workspace or global owner. Both report the project pack in
`memory_packs.project`. `chosen` means the pack is usable. Every other
state means the pack is refused: a session with that pack saves no new
memories, and a project with that pack runs no nightly tasks.

Apps ignore unknown members of `memory_packs`, such as a future `agent`
member. Treat any unknown `state` as not usable and show `reason` if it
is present. `name` and `version` are included only when known; `reason`
is absent for `chosen`.

| State | Session meta | Project memory stats |
| --- | --- | --- |
| `chosen` | `meta-memory-pack-chosen.json` | `memories-stats-memory-pack-chosen.json` |
| `unresolved` | `meta-memory-pack-unresolved.json` | `memories-stats-memory-pack-unresolved.json` |
| `conflict` | `meta-memory-pack-conflict.json` | `memories-stats-memory-pack-conflict.json` |
| `blocked` | `meta-memory-pack-blocked.json` | `memories-stats-memory-pack-blocked.json` |
| `unavailable` | `meta-memory-pack-unavailable.json` | `memories-stats-memory-pack-unavailable.json` |

All [v25](../mc-app-read-samples-v25/README.md) JSON samples are copied
byte-for-byte. The ten new samples come from app reads against seeded
temporary stores.

On `facts.page`, `reason` is an open string: `stopped` means a session stop consumed the displayed retry attempt.

To regenerate the samples and sorted `SHA256SUMS`:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v26 -- --exact
```
