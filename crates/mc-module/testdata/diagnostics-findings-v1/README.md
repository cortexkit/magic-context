# `diagnostics.findings` v1 examples

These are generated from the same reply builder as the management operation. The test uses disposable databases and a fixed clock. `reply-findings.json` contains all four observed fault checks; `reply-unavailable.json` shows the separate case where the evidence cannot be read. The cap applies to the compact wire bytes, not the pretty-printed example.

Regenerate the replies from the repository root:

```sh
MC_UPDATE_DIAGNOSTICS_FINDINGS_VECTORS=1 RUST_MIN_STACK=8388608 \
  cargo test --locked -p mc-module --lib diagnostics_findings_v1_vectors_match_serving_replies
```
