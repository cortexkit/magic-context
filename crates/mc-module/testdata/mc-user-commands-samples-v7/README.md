# ck-mc user-command samples, version 7

Version 7 is [version 6](../mc-user-commands-samples-v6/README.md) without the
`status` command. The apps show status in the session's context pane instead.
This does not change `ctx-status` in the runner's tool catalog.

- `describe.json` drops the `status` declaration and updates the digest.
  The `flush` and `wrapup` declarations are unchanged.
- `status-unknown-command.json` is the refusal a preview or run of the old
  `status` command now receives.

All other JSON files are copied from version 6 byte for byte; their lines in
`SHA256SUMS` are unchanged. Version 6 remains as tagged.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner::owner_commands_record_v7_samples
```

For a read-only checkout, set `MC_USER_COMMAND_SAMPLES_V7_DIR` to a writable
output folder and copy the generated JSON files and `SHA256SUMS` back here.
