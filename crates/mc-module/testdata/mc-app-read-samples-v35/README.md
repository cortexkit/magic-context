# mc-app-read-samples-v35

`memories.fit` is a desktop app read. It selects the memories a new history
head would show at `as_of_ms`, then pages the candidates in rank order.
Each candidate's `text` is its memory content, as in `memories.page`.
The read does not show the current head's text or change any setting.

- [`memories-fit-project-limit.json`](memories-fit-project-limit.json) uses the
  session's exact tokenizer and the project's limit. A large row is left out
  while a smaller row below it is shown. Another large row goes on the mural.
- [`memories-fit-override.json`](memories-fit-override.json) raises the limit.
  The rows that did not fit before now fit as text.
- [`memories-fit-estimate.json`](memories-fit-estimate.json) has no session.
  The read estimates tokens and shows which rows could go on a mural.
- [`memories-fit-model-without-images.json`](memories-fit-model-without-images.json)
  uses a session whose model does not read images. No row goes on the mural.
- [`memories-fit-empty.json`](memories-fit-empty.json) has no candidates at
  any of the three levels.
- [`memories-fit-memory-off.json`](memories-fit-memory-off.json) shows memory
  and the mural off for a project that has memories.
- [`memories-fit-page-1.json`](memories-fit-page-1.json) returns a cursor.
  [`memories-fit-page-2.json`](memories-fit-page-2.json) repeats the header and
  returns the remaining candidates with `next: null`. The cursor names the
  ordered candidate rows and states, not the time of the count. A cursor never
  starts a count: when the saved ranking has expired it gets `bad_cursor`.
  After a recount the header of a later page can differ from an earlier
  page's (`as_of_ms` always); show the newest page's header.
- [`memories-fit-stale-cursor.json`](memories-fit-stale-cursor.json) refuses
  that cursor after a memory changes. Start again without the cursor.
- [`memories-fit-unknown-project.json`](memories-fit-unknown-project.json)
  refuses a project that has no session known to the module.
- [`memories-fit-invalid-budget.json`](memories-fit-invalid-budget.json)
  refuses an override below the minimum.
- [`memories-fit-foreign-session.json`](memories-fit-foreign-session.json)
  refuses a session that belongs to a different project.
- [`memories-fit-worker-session.json`](memories-fit-worker-session.json)
  refuses a worker, which has no history head.
- [`memories-fit-not-ready.json`](memories-fit-not-ready.json) gives a retry
  time when the ranking does not finish before the read deadline. If a
  needed managed settings view has not arrived, the fit answers not ready
  at once and the app asks again with the same retry rule.

All JSON files from [v34](../mc-app-read-samples-v34/README.md) are
byte-identical. `SHA256SUMS` pins the complete set in filename order.

To regenerate the examples and the checksums:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test -p mc-module --lib --locked app_read::fit_tests::samples_v35 -- --exact
```

## Memory search, carried from v34

`memories.page` keeps its replies and cursors. The optional `text` filter is
split into words at white space. Every word must match the memory's text; the
words can be anywhere, in any order. A word matches as part of a word or as a
whole word, ignoring letter case, at every level (`project`, `workspace`,
`global`). The Turkish dotted and dotless `i` are treated as `i` (`istanbul`
matches `İstanbul`); no other accent is removed. Projects and workspaces also
match word forms through the full-text index, as before. A word without a
letter or digit is ignored; when no word is left, the read refuses `text` with
`invalid_params`.

- [`memories-page-search-partial.json`](memories-page-search-partial.json)
  finds a project memory by parts of two words in the other order.
- [`memories-page-search-global.json`](memories-page-search-global.json)
  does the same for a memory about the person.
