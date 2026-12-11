# ck-mc user-command samples, version 10

This set keeps every case from [version 9](../mc-user-commands-samples-v9/README.md)
and records the outputs that changed with the keeper. Versions 6–9 remain as
tagged. `SHA256SUMS` covers every JSON sample in this set.

## Changes from version 9

- `describe.json` adds the `keeper` choice to `dreamer_run_now`, using the
  same title as `dreamer.status`. The describe digest changes with it.
- `dreamer-run-now-preview.json` and `dreamer-run-now-preview-locked.json`
  have new `version` tokens because the preview includes the project's task
  schedules. Their other fields and the run reply are unchanged. Use the
  returned version rather than assuming it is stable across module upgrades.
- `keeper-accept.json` and `keeper-keep.json` show arguments and text replies
  for `ctx_memory`, not `commands.run`. Both calls name the memory ID first
  and the exact open proposal number second. `accept` with empty `content`
  applies the proposed text; `keep` declines the proposal and keeps the
  current memory. Answer on the computer that runs the project's keeper.

The other 49 JSON files are unchanged from v9.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner_commands_record_v10_samples
```

Set `MC_USER_COMMAND_SAMPLES_V10_DIR` to write the generated JSON files and
`SHA256SUMS` to another folder for review before copying them here.
