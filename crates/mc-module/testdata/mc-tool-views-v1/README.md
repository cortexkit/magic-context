# Magic Context tool-view samples, revision 1

Each `ctx_*.json` file lists the current structural variants of one tool. Each
variant includes its `tool.views` manifest and three synthetic call/player
projections: `green` (record and any applicable detail/read), `red` (tool error),
and `legacy` (stored result with no display data). Both note schemas are present.
The history sample is cut, and the archive sample includes a detached
meaning-only hit with no highlight spans. The examples describe fictitious data.

The generator is the Rust test `samples_match_the_published_views_and_checked_bytes`.
It fetches the manifests through an in-process provider route and checks the
binding, schemas, record/detail bodies and rendered rows/pages before writing.
For regeneration on a Linux build checkout, run from the repository root:

```sh
MC_REGENERATE_TOOL_VIEW_SAMPLES="$PWD/crates/mc-module/testdata/mc-tool-views-v1" \
  cargo test -p mc-module --lib --locked --features managed-settings \
  samples_match_the_published_views_and_checked_bytes
```

Without the environment variable, the same test verifies the checked-in JSON
and `SHA256SUMS` byte for byte. The fixture assertions use fixed expected data;
the checksums detect serialization drift, not behavioral correctness by themselves.
