# ck-mc user-command samples, version 13

This set retains every [version 12](../mc-user-commands-samples-v12/README.md) reply and adds `wrapup-preview-personal.json`. A personal chat's preview says that the saved summaries replace older messages together when the wrap-up ends. The managed-agent preview still says they wait for a rebuild or flush. Earlier sets remain frozen.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner_commands_record_v13_samples
```

Set `MC_USER_COMMAND_SAMPLES_V13_DIR` to write the JSON files and `SHA256SUMS` to another folder for review.
