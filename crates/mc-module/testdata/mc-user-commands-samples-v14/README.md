# ck-mc user-command samples, version 14

**Changed against [version 13](../mc-user-commands-samples-v13/README.md):** only the names of nightly tasks, in `describe.json` (the `label` of each task `dreamer_run_now` offers) and `dreamer-run-now-preview.json` (`effect`); they are now the names in Settings, for example `Rate how important memories are` instead of `Classify memories`. The list's `digest` follows from them. No form changed.

Every other reply is the same byte for byte. Earlier sets remain frozen. `SHA256SUMS` covers every JSON sample in this set.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner_commands_record_v14_samples
```

Set `MC_USER_COMMAND_SAMPLES_V14_DIR` to write the JSON files and `SHA256SUMS` to another folder for review.
