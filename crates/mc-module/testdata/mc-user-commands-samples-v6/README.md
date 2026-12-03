# ck-mc user-command samples, version 6

Version 6 is [version 5](../mc-user-commands-samples-v5/README.md) with one
change: `dreamer_run_now` names each dreamer task by the title the app read
`dreamer.status` shows on the task's row. Everything version 5's README (and
the READMEs it builds on) says still holds; every other version 5 sample is
copied byte for byte, and version 5 stays as it was tagged.

## What changed: one name per dreamer task

Before, the `task` choice of `dreamer_run_now` labelled each task with its
kind spelled out (`compress-cues` was "Compress cues"), while `dreamer.status`
showed the same task as "Shorten memory cues". Both now use the status title.
The choice values are unchanged: the command still takes the bare kind.

Two files differ from version 5:

- `describe.json`: the `dreamer_run_now` `task` option labels, and the
  description's `digest`, which covers them.

  | Value | Version 5 label | Version 6 label |
  |---|---|---|
  | `classify-memories` | Classify memories | Classify memories |
  | `compress-cues` | Compress cues | Shorten memory cues |
  | `curate` | Curate | Tidy memories |
  | `maintain-docs` | Maintain docs | Maintain project documents |
  | `map-memories` | Map memories | Map memories to files |
  | `reflect-events` | Reflect events | Learn from corrections |
  | `refresh-primers` | Refresh primers | Refresh primers |
  | `verify` | Verify | Check recent memories |
  | `verify-broad` | Verify broad | Check all memories |

- `dreamer-run-now-preview.json`: the preview's `effect` names the task by its
  title, quoted so any title reads as a name mid-sentence:

  - Version 5: `Runs Classify memories for this project now; it counts as the task's scheduled run.`
  - Version 6: `Runs the task "Classify memories" for this project now; it counts as the task's scheduled run.`

A task kind that `dreamer.status` has no title for keeps its spelled-out
kind (`some-kind` is "Some kind") in both places, so a label is never blank.
Show a label as it is; to identify a task, read the option's `value`.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner::owner_commands_record_v6_samples
```

When the checkout is read-only, also set `MC_USER_COMMAND_SAMPLES_V6_DIR` to a
writable output folder, then copy the generated JSON files and `SHA256SUMS`
back here. `SHA256SUMS` covers the JSON files.
