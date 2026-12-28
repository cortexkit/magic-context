# ck-mc user-command samples, version 11

This set records the current replies for every case in [version 10](../mc-user-commands-samples-v10/README.md), as well as the live flush and wrap-up cases from version 1 and the flush-memory samples. Earlier sets remain frozen. `SHA256SUMS` covers every JSON sample in this set.

## Changes from version 10

Count nouns are singular exactly when the value is one. Flush effects name the queued drops and cleanup that actually land. The set also includes the current flush and wrap-up replies from the earlier session sample sets.

The two version 1 status previews have no successor: the status command was removed. `status-unknown-command.json` records its current answer instead.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner_commands_record_v11_samples
```

Set `MC_USER_COMMAND_SAMPLES_V11_DIR` to write the generated JSON files and `SHA256SUMS` to another folder for review before copying them here.

`flush-preview-new-summaries.json` is new in this set: summaries wait in a chat that already has its head, and the effect says that they replace the summarized messages.

One more effect can come without a sample: "Brings what this chat is shown up to date in one rebuild". It is the text for a rebuild with no drop, no waiting summary and no changed memory, for example when only the names of the memory categories changed.
