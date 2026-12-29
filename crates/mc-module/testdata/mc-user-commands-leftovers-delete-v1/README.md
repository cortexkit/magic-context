# Removed-project delete command samples

These are `user-commands/v1` module replies from Magic Context's real
command handler. `describe.json` is the module declaration used by the app's
command list. The request names a project, the digest of this computer's kept
removal review, and comma-separated reviewed group IDs.

- `preview.json` shows the reviewed counts and where the deletion applies.
- `preview-project-exists.json` and `preview-review-expired.json` show refusals.
- `run-applied.json` shows a finished deletion; `run-started.json` shows a
  durable approval with work still pending. Read `project.removal_status` with
  the command's request ID to follow progress.
- `run-declined.json` shows that declining confirmation deletes nothing.

Regenerate on the Linux build server by setting `MC_LEFTOVERS_DELETE_SAMPLES`
to a writable output directory and running:

```sh
RUST_MIN_STACK=33554432 cargo test --locked -p mc-module \
  --features agent-data,managed-settings,memory-replica --lib \
  -- leftovers_command_samples_from_the_handler
```

Copy the JSON files and `SHA256SUMS` back from that directory. Without the
environment variable the test compares the live replies to the recorded bytes.
