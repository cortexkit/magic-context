# Memory pack change preview, schema 1

Each JSON file pairs the parameters of `memory.pack_change_preview` with the
answer produced by the module's preview function. Each element of
`request.manifests` is a complete published package `ck.json`, not the authoring
`manifest.json` or an archive. Element 0 is the proposed pack. Parents may
appear in any order after it. The required root uses the published
`@cortexkit/memory-base` name; all other packages use example names under
`@example/`.

The clock is fixed at `1800000000000` ms. The two-category and compatible-parent
samples have two `swe:naming` rows, one `swe:architecture` row, and one
`example.desk:people` row that the pack declares. The zero sample has no rows.
The inherited sample has one `example.desk:people` row, declared only by the
proposed pack's parent. All rows are active or permanent project-level rows of
`pj-sample`. Refusals also go through the preview function. An invalid request
envelope reports `invalid_params` with a field and no manifest index.

`SHA256SUMS` pins the generated JSON bytes. To regenerate from the repository
root, run:

```sh
MC_PACK_PREVIEW_SAMPLES_OUT="$PWD/crates/mc-module/testdata/memory-pack-preview-v1" \
  cargo test -p mc-module --lib --locked memory_profile::preview_tests::pack_change_preview_samples
```

Without the environment variable, the test checks the committed bytes and
checksum list instead of writing them.
