# Sealed move-list samples (`move-row-numbers-v3`)

The three cases use the same synthetic inputs and fixed clock as v2: `after` (OpenCode 2),
`omp` (Oh My Pi with a compaction summary), and `omp-parts` (Oh My Pi with an answered tool call
and an empty text block). These are actual `session.import` and `harness_move.list_page` frame
bodies. Each `.sealed.json` reassembles the pages and matches the length and digest in its import
reply.

Only text copied from an Oh My Pi user or assistant message has the new `text_ordinal` member.
It is the zero-based count among the source message's text blocks, counting empty blocks. A
plain-string message has one text block. Other parts, custom messages (even a single text block),
branch and compaction summaries, shell executions, and tool results never carry this member.
OpenCode 2 is unchanged. Removing only `text_ordinal` restores the exact v2 sealed bytes; the list
IDs, byte counts, digests and page offsets describe each recording, not reusable live requests.

Re-record on Linux, without running any other sample recorder concurrently:

```sh
nice -n 10 env CARGO_INCREMENTAL=0 cargo nextest run --locked -p broca-module-serve --features test-clock --test omp_samples --run-ignored only -E 'test(=record_move_row_numbers_v3)'
```

`SHA256SUMS` covers every file in this set except itself.
