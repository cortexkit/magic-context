# ck-mc child scope samples, version 1

These records come from `scope.sync` on the in-process Subc daemon. A nightly task names its project directly. A quick summary and a Fonso's summary name only their respective parent scopes; the daemon supplies project and agent attribution in the runner's bind. The Fonso example includes the service's refusals while the parent is pending, when it has ended, and when a re-point would change the payer.

Each scope is ephemeral and lists the runners that can carry it. The generated child ref and temporary workdir are normalized after checking the runner received the actual published ref and epoch. The refusal's daemon-local record version is omitted.

Regenerate the JSON files and `SHA256SUMS` with:

```sh
MC_UPDATE_CHILD_SCOPE_SAMPLES="$PWD/crates/mc-module/testdata/mc-child-scopes-v1" \
  cargo test --locked -p mc-module --features agent-data,managed-settings,memory-replica \
    --test registration_live named_child_scopes_resume_after_an_alpha4_sync_on_the_live_daemon
```
