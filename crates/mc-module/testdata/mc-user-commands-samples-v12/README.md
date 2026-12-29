# ck-mc user-command samples, version 12

This set records the current replies for every case in [version 11](../mc-user-commands-samples-v11/README.md) and two new ones. Earlier sets remain frozen. `SHA256SUMS` covers every JSON sample in this set.

## Changes from version 11

Only previews of `flush` change:

- A fact whose value is 0 is left out. So `Memory changes`, `Summaries replace`, `Queued drops`, `Drops remove` and `Cleanup removes` can each be missing. `Rewrites once` and the figure `Context after` always come.
- `Summaries replace` is new: about how many tokens of messages leave the chat because summaries stand for them. They used to count as `Cleanup removes`. The facts come in the order of the list above.
- When summaries wait and memories changed, the effect names both. The two new samples show it: `flush-preview-new-summaries-and-memory.json` and `flush-preview-new-summaries-memory-and-drops.json`. In place of "queued drops" the effect can say "cleanup" or "queued drops and cleanup".

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner_commands_record_v12_samples
```

Set `MC_USER_COMMAND_SAMPLES_V12_DIR` to write the generated JSON files and `SHA256SUMS` to another folder for review before copying them here.

One effect has no sample: "Brings what this chat is shown up to date in one rebuild". It is the text for a rebuild with no drop, no waiting summary and no changed memory, for example when only the names of the memory categories changed.
