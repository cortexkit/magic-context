# ck-mc user-command samples, version 8

Version 8 is [version 7](../mc-user-commands-samples-v7/README.md) with one
new run reply for the `wrapup` command ("Summarize history").

- `wrapup-run-not-ready.json`: the run outcome `not_ready`. Nothing was
  started and nothing is wrong with the chat: Magic Context has not read the
  chat's transcript (or the view its runner applies) yet, or that read failed
  for a reason that passes by itself, or the chat has to run once more before
  its history can be summarized. The person tries again. Suggested wording for
  the apps: "Not ready yet. Try again in a moment."

A chat that is not in memory now gets a `wrapup` preview from its saved state
alone, offering Run; the run reads the chat's transcript first and answers
`not_ready` when that read does not succeed. A chat in memory whose
transcript is not read yet answers the same instead of `not_managed`.
`not_managed` remains the answer for a chat Magic Context does not summarize
(it never set the chat up, or the runner refused it as the chat's
summarizer).

All other JSON files are copied from version 7 byte for byte; their lines in
`SHA256SUMS` are unchanged. Version 7 remains as tagged.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner::owner_commands_record_v8_samples
```

For a read-only checkout, set `MC_USER_COMMAND_SAMPLES_V8_DIR` to a writable
output folder and copy the generated JSON files and `SHA256SUMS` back here.
