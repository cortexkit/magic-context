# mc-app-read-samples-v37

These samples describe the project memory pack fields for app readers before
ck-mc starts sending them. They extend the
[v26 memory pack contract](../mc-app-read-samples-v26/README.md). The same
`memory_packs.project` object appears in the `session_data.read` meta row and
the project owner's `memories.stats` result. Workspace and global stats still
omit `memory_packs`.

- `origin` is `built_in` for an explicitly selected pack served from the copy
  compiled into ck-mc, or `catalog` for a pack from the catalog. Older replies
  and replies without a project record can omit it.
- A catalog pack can carry `publisher: { "scope": "@example" }`. Show
  “not from CortexKit” for a catalog pack unless its publisher has
  `first_party: true`. Entorhinal, the package registry, supplies that
  certification for the exact package; a scope or pack name by itself does
  not prove certification.
- `loading` is temporary: the pack is being read on this computer. Show its
  `reason`; it is not an available pack. A later read can report `chosen` or a
  refusal. `unavailable` can also change when the pack becomes usable.
- `chosen` remains the only usable state. Keep accepting replies without the
  new fields, ignore new members and treat unknown states as not usable.

| Example | Session meta | Project memory stats |
| --- | --- | --- |
| Explicit pack served from the compiled copy | [meta](meta-memory-pack-built-in.json) | [stats](memories-stats-memory-pack-built-in.json) |
| Catalog pack with CortexKit certification | [meta](meta-memory-pack-catalog-certified.json) | [stats](memories-stats-memory-pack-catalog-certified.json) |
| Catalog pack without CortexKit certification | [meta](meta-memory-pack-catalog-third-party.json) | [stats](memories-stats-memory-pack-catalog-third-party.json) |
| Catalog pack still loading | [meta](meta-memory-pack-loading.json) | [stats](memories-stats-memory-pack-loading.json) |
| Catalog pack not on this computer | [meta](meta-memory-pack-catalog-unavailable.json) | [stats](memories-stats-memory-pack-catalog-unavailable.json) |

All [v36](../mc-app-read-samples-v36/README.md) JSON samples are carried forward
byte for byte. The ten new examples use the same request and reply envelopes
as v36, with the new pack states and fields. `SHA256SUMS` pins the complete set
in filename order.
