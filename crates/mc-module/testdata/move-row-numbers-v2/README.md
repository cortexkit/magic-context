# Sealed move-list samples (`move-row-numbers-v2`)

These are real `session.import` and `harness_move.list_page` frame bodies recorded on Linux
using the same synthetic inputs and fixed clock as v1. The `.sealed.json` files reassemble the
decoded pages and match the byte count and SHA-256 from the import reply.

- `after`: OpenCode 2 export with an unsigned reasoning block and text.
- `omp`: Oh My Pi `01-compaction`, sealed without a supplied source map.
- `omp-parts`: a branch adapted from Oh My Pi `07-cleanup`, with a tool call, its result and an
  empty text part.

Compared with v1, each part that `session.entries` serves now carries `edit_id` (the value to use
for a part's `Drop` or `Replace`) and `digest` (the value for `Replace.expect`). Tool results and
empty text still have their position as `part` but omit both new members. The Oh My Pi rows also
show the `pi` journal-entry metadata that shipped after v1 and is unchanged by the edit metadata.
Removing these additions restores the exact v1 sealed bytes. The separately minted list IDs,
byte counts, digests and page offsets describe each recording, not reusable live requests.

Re-record on Linux, without running any other sample recorder concurrently:

```sh
nice -n 10 env CARGO_INCREMENTAL=0 cargo nextest run --locked -p broca-module-serve --features test-clock --test omp_samples --run-ignored only -E 'test(=record_move_row_numbers_v2)'
```

`SHA256SUMS` covers every file in this set except itself.
