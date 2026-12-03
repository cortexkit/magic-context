# mc-app-read-samples-v29

The dreamer runs Magic Context's nightly maintenance tasks.

Each `dreamer.run` entry in `dropped` keeps its diagnostic `reason` and,
where available, its `memory_id`. A classified entry also has a `kind` and
a `summary`. A legacy or unclassified entry has neither new member. The
app can show `summary` without parsing `reason`.

| `kind` | `summary` |
| --- | --- |
| `changed` | It changed after the dreamer read it. |
| `gone` | It is no longer an active memory here. |
| `protected` | It is protected, so the dreamer never changes it. |
| `not_covered` | This task does not handle memories of this kind. |
| `unproven` | The dreamer did not have enough evidence for the change. |
| `loses_meaning` | The new text would have dropped or reversed part of the memory. |
| `duplicate` | The new text would repeat another memory. |
| `nothing_to_do` | Nothing needed to change. |
| `unreadable` | The dreamer's proposal was incomplete or could not be read. |
| `no_undo` | The change could not be recorded for undo, so it was not made. |
| `deferred` | The model provider refused the request. The dreamer tries again later. |
| `unsuitable_text` | The new text did not follow the writing rules. |

Files that differ from [v28](../mc-app-read-samples-v28/README.md):

| File | What changed |
| --- | --- |
| `dreamer-run.json`, `fed-app-dreamer-run.json` | The illustrative run shows one entry of every kind and one unclassified entry. Its old fixture-only `shareable=true` reason is replaced by a live-memory refusal the code produces. |
| `README.md` | Describes the two optional members and lists their values. |
| `SHA256SUMS` | Pins the sorted JSON samples. |

All other JSON samples are copied byte for byte from v28.

To regenerate the samples and sorted `SHA256SUMS`:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v29 -- --exact
```
