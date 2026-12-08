# Sealed move-list samples (`move-row-numbers-v1`)

Recorded on Linux from the real `session.import` and `harness_move.list_page` handlers over module serve. Each request and reply file contains the exact UTF-8 frame body, without transport headers or pretty-printing. Each `.sealed.json` is the concatenation of the decoded `data_base64` chunks in that case, checked against the byte count and SHA-256 from the import reply.

- `before`: the OpenCode 2 export and source map sealed by the pre-writer build (`8ddf0800a`).
- `after`: the same export, map, destination and fixed fixture clock on the writer build (`6eff903f3`). The original numbers-only description predates the `parts` contract with Magic Context, the `compaction-runner/v1` reader: `parts` names each placed block so the reader can target it in a view. Removing `numbers` and `parts` from the sealed rows gives back the full pre-writer request byte for byte. The list id is minted per import; page offsets and data and the import reply's digest refer to each version's own sealed bytes.
- `omp`: Oh My Pi fixture `01-compaction` sealed by the writer build. The import omits `source_map`; the first row names the compaction entry, followed by the rows placed from the selected branch.
- `omp-parts`: a branch adapted from Oh My Pi fixture `07-cleanup`. Dropping redacted thinking before the assistant's text and tool call makes the row carry `source_parts`; the call carries `call_id` and is followed by its tool result. The final assistant text has `empty: true` and takes no number.

The recorder uses synthetic sessions and `/tmp/broca-omp-samples/home`, which it removes after recording. It supplies the same import timestamp (`1735689700000` Unix milliseconds) to the real store in both builds so the sealed `now` does not vary between captures. These captures are observations, not reusable live requests.

To re-record, keep this recorder and sample directory when building on Linux from `8ddf0800a`, before sealed rows carried `numbers` or `parts`. Run the following to record the baseline, then rebuild on the writer build and run the same command **without** `BROCA_OMP_SAMPLES_BEFORE_NUMBERS=1` to record `after`, `omp` and `omp-parts` and check against the baseline. To record only `omp-parts` on the writer build, replace `BROCA_OMP_SAMPLES_BEFORE_NUMBERS=1` with `BROCA_OMP_SAMPLES_ONLY_PARTS=<path to a writable copy of this sample directory>`. Do not run these recorders concurrently: they use the same fixed fixture path.

```sh
nice -n 10 env CARGO_INCREMENTAL=0 BROCA_OMP_SAMPLES_BEFORE_NUMBERS=1 cargo nextest run --locked -p broca-module-serve --features test-clock --test omp_samples --run-ignored only -E 'test(=record_move_row_numbers)'
```

`SHA256SUMS` covers every file in this set except itself.
