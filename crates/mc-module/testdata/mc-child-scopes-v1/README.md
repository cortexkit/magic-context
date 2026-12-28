# ck-mc child scope samples, version 1

These records come from `scope.sync` for two different side-chat payers: a project's nightly task and the summary of a project chat with no Fonso. Each scope is ephemeral, names exactly its project and lists the runners that can carry it. The generated scope reference and temporary work directory are normalized, after checking the child selected the published ref and epoch.

Regenerate the JSON files and `SHA256SUMS` with:

```sh
MC_UPDATE_PAYER_SAMPLES=1 cargo test -p mc-module --lib --locked payer_wire_samples_match_the_recorded_bytes
```
