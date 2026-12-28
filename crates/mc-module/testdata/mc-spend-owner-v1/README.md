# ck-mc spend owner samples, version 1

Each pair records the `budget.verdict` question and `spend.event.ingest` report for one paid request against a loopback provider. A Fonso's own search and rerank name the Fonso and project. A worker's search names its Fonso, without giving it the Fonso's memory profile. Background indexing names only the project, and the last search names neither.

The test checks the actual request and report use the same request ID and owner before normalizing the generated ID and wall-clock time. Regenerate the JSON files and `SHA256SUMS` with:

```sh
MC_UPDATE_PAYER_SAMPLES=1 cargo test -p mc-module --lib --locked payer_wire_samples_match_the_recorded_bytes
```
