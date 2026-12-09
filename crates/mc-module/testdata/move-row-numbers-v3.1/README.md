# Sealed Oh My Pi text-ordinal samples (`move-row-numbers-v3.1`)

This supplements v3 with one synthetic Oh My Pi branch; the wire format has not changed.
`source.jsonl` is the exact journal imported: one session header and three message lines.
The image refers to the synthetic PNG in `crates/ck-session-import/tests/fixtures/omp-19.4.9/blobs/`,
named by the SHA-256 in the source line.

| Source line | Sealed row (`source_mid`) | Expected `text_ordinal` by content position |
|---|---|---|
| 2 | `plain` — user with plain-string content | Text at position 0 has ordinal 0. |
| 3 | `thinking` — assistant with `[thinking, text, empty text, text]` | Reasoning at position 0 has no ordinal. Texts at positions 1, 2 and 3 have ordinals 0, 1 and 2. The empty text is kept with `empty: true` and no `edit_id` or `digest`. |
| 4 | `image` — user with `[image, text]` | The file at position 0 has no ordinal. Text at position 1 has ordinal 0. |

The `omp-text-ordinals` request and reply files are the real `session.import` and
`harness_move.list_page` frame bodies. The `.sealed.json` file is the concatenation of the
decoded pages and matches the length and digest in the import reply. The list handle and
page requests belong to this recording, not to a live session.

Re-record on Linux without running any other sample recorder concurrently:

```sh
nice -n 10 env CARGO_INCREMENTAL=0 cargo nextest run --locked -p broca-module-serve --features test-clock --test omp_samples --run-ignored only -E 'test(=record_move_row_numbers_v3_1)'
```

`SHA256SUMS` covers every file in this set except itself.
