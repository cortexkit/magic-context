# mc-app-read-samples-v28

`facts.page` takes an optional `session` filter, using the same
`{runner, harness, session}` object as `notes.page`. The filter keeps only
that chat's waiting facts in the selected project, in ascending fact ID
order. A chat outside that project or unknown to the module returns an
empty page. Unfiltered cursors still work; a filtered cursor belongs to its
project and session.

A fact row carries `session`, the same object as in `sessions.page`, when
the publication's source can be matched to one session. The field is absent
when the store cannot identify that session unambiguously.

`dreamer.run` adds `changed_memories`, one `{id, action?}` entry per
`changed_memory_ids` entry, in the same order. The action compares the first
`before` to the last `after`: `merged`, `archived`, `added`, or `rewritten`.
Only a `merged` entry can carry `into`, the final merge target's memory ID
when recorded. `action` is absent if the journal does not support a
classification. The existing `changes` totals count decision rows, while
the new list counts distinct memories, so the numbers can differ.

Files that differ from [v27](../mc-app-read-samples-v27/README.md):

| File | What changed |
| --- | --- |
| `facts-page.json`, `facts-page-2.json`, `fed-app-facts-page.json` | `session` on each fact row |
| `dreamer-run.json`, `fed-app-dreamer-run.json` | `changed_memories` with one `rewritten` entry |
| `dreamer-run-running.json` | Empty `changed_memories` |
| `facts-page-by-session.json` | New sample with the `session` request filter |
| `dreamer-run-actions.json` | New sample with all four actions, including `into` on the merge |

Every other JSON sample is copied byte for byte from v27. The empty and
refused facts pages have no fact rows to change, and the refused run has
no run object.

To regenerate the samples and sorted `SHA256SUMS`:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v28 -- --exact
```
