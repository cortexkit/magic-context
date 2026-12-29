# Run all project dreamer tasks

`dreamer_run_all` is a `user-commands/v1` command with subject `project` and
no arguments. These samples are recorded from the module's command handler.
`command.json` is its entry in `commands.describe`. `preview.json` lists the
project's enabled tasks; it does not check whether any task has work. Run
answers `started` after making the tasks due. They run in sequence as normal
scheduled work, without a model call when there is no work.

Regenerate on the Linux build server by setting `MC_DREAMER_RUN_ALL_SAMPLES`
to a writable output directory and running:

```sh
RUST_MIN_STACK=33554432 cargo test --locked -p mc-module \
  --features agent-data,managed-settings,memory-replica --lib \
  dreamer_run_all_samples_from_the_handler
```

Without the environment variable, the test compares the replies to these
files and verifies `SHA256SUMS`.
