# ck-mc user-command samples, version 7

Version 7 is [version 6](../mc-user-commands-samples-v6/README.md) without the
`status` command. The apps show status in the session's context pane instead.
This does not change `ctx-status` in the runner's tool catalog.

- `describe.json` drops the `status` declaration and updates the digest.
  The `flush` and `wrapup` declarations are unchanged.
- `status-unknown-command.json` is the refusal a preview or run of the old
  `status` command now receives.
- `wrapup-preview-building.json` shows `Summarizer: building` while a summary
  run is in flight.
- `wrapup-preview-paused-account-wait.json` shows `Summarizer: paused` during
  an account wait, followed by a `Waits for` duration in milliseconds.
- `wrapup-preview-paused-failed-run.json` shows `Summarizer: paused` during
  the pause after a failed run, with no account wait and no duration fact.

An available wrapup preview reports `paused` only if no run is in flight and
either an account wait has not expired or the session is still in backoff after
a failed run. The `Waits for` fact accompanies a recorded account wait, not
failure backoff; its value is zero if that wait has expired. With neither pause
nor an in-flight run, the fact is `ready`, as in the
[original available preview](../mc-user-commands-samples-v1/wrapup-preview-available.json).

All other JSON files are copied from version 6 byte for byte; their lines in
`SHA256SUMS` are unchanged. Version 6 remains as tagged.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner::owner_commands_record_v7_samples
```

For a read-only checkout, set `MC_USER_COMMAND_SAMPLES_V7_DIR` to a writable
output folder and copy the generated JSON files and `SHA256SUMS` back here.
