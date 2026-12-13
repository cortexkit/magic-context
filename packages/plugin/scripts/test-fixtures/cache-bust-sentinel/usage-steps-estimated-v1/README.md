# Usage step feed estimates v1

Synthetic samples from the `usage.steps.read` and `usage.steps.subscribe` handlers.
The read includes reported usage with measured zero reasoning, a stopped step
with estimated output and unknown hidden reasoning, and a crash with estimated
input but no output or reasoning counters. The notice carries only `through`,
the newest committed feed cursor.

Regenerate with `ASTROCYTE_REGENERATE_STEP_ESTIMATES=1 cargo test --workspace
--locked stopped_step_estimate_vectors_match_real_step_feed_handlers`. The ordinary
test checks the samples, SOURCE.md, SHA256SUMS and this README byte for byte. Once
shared, keep the bytes pinned and add a versioned folder for any changes.

| File | SHA-256 |
| --- | --- |
| `reply-feed-read.json` | `6d5723c0560ade68c01a56ccdc24fc75bad4f931cbbaed234856997281adef57` |
| `notice-feed-subscribe.json` | `7546cc837d2b55bd20f5e8b4bf8365f0b8d317b77d40d0b0c93d700df913c314` |
| `SOURCE.md` | `ee084771741e4ed0cd6754908d9b896b662a3bd9c21dff3a3610e78dee187957` |
