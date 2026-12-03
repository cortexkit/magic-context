# mc-app-read-samples-v30

`dreamer.status {project}` reports `included` alongside `enabled` whenever
module settings are attached. `enabled` is the computer-wide dreamer switch.
`included` says whether the effective `dreamer.projects` setting covers the
project, even when the computer-wide switch is off. An unset list covers all
known projects; an explicit list covers only its listed project IDs. An
unreadable list covers no projects. Without attached settings, both members are
absent.

Files that differ from [v29](../mc-app-read-samples-v29/README.md):

| File | What changed |
| --- | --- |
| `dreamer-status.json`, `dreamer-status-empty.json`, `dreamer-status-forms.json`, `fed-app-dreamer-status.json` | Each successful reply adds `included: true` because the list is unset. |
| `dreamer-status-excluded.json` | A new reply for a project outside the list: `included: false`, `enabled: true`, and no tasks. |
| `dreamer-status-included-unscheduled.json` | A new reply for the same project when listed but not yet scheduled: `included: true`, `enabled: true`, and no tasks. |
| `README.md` | Describes the new member and samples. |
| `SHA256SUMS` | Pins the sorted JSON samples. |

All other JSON samples are copied byte for byte from v29.

To regenerate the samples and sorted `SHA256SUMS`:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v30 -- --exact
```
