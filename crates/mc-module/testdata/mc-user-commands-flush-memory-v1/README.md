# Flush with changed memories, and a wrap-up with nothing to do

These bodies come from the real command handlers with invented sessions. They
add to `mc-user-commands-samples-v10`; nothing in that set changes.
Regenerate them with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked flush_with_memories_records_its_samples
```

When the checkout is read-only, set `MC_FLUSH_MEMORY_SAMPLES_DIR` to a writable
folder and copy the files back here. `SHA256SUMS` covers every JSON file.

- `flush-preview-memory-changes.json`: one memory was corrected and nothing
  else waits. `Queued drops` is 0, and Flush is available all the same.
- `flush-preview-memory-changes-and-drops.json`: the same with a queued drop.
- `flush-preview-first-head.json`: the project got its first two memories
  after the chat had begun, so the chat has not seen its project's memories
  and documents. Flush shows them.
- `flush-preview-first-head-and-drops.json`: the same with a queued drop.
- `wrapup-run-no-safe-boundary.json`: the run of "Summarize history" found
  nothing to summarize, because the cut would fall before the first message.
  It is an ordinary end. It can follow a preview that said `available`: the
  preview of a chat that isn't in memory is made from its saved state, which
  has no message counts.

The fact `Memory changes` appears only when it is above 0, and then it is the
first one, because a list of commands may show only the first fact. Its noun
is `memory` for 1 and `memories` otherwise.

The two new effects are "Shows the changed memories in one rebuild" and "Shows
this chat its project's memories and documents in one rebuild". When Flush
also removes something, they name it: " and lands" or ", and lands", followed
by "queued drops", "cleanup" or "queued drops and cleanup".
