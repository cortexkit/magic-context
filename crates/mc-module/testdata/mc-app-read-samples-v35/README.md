# mc-app-read-samples-v35

`memories.fit` is a desktop app read. It selects the memories a new history
head would show at `as_of_ms`, then pages the candidates in rank order.
It does not show the current head's text or change any setting.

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
  returns the remaining candidates with `next: null`.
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
  time when the ranking does not finish before the read deadline.

All JSON files from [v34](../mc-app-read-samples-v34/README.md) are
byte-identical. `SHA256SUMS` pins the complete set in filename order.

To regenerate the examples and the checksums:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test -p mc-module --lib --locked app_read::fit_tests::samples_v35 -- --exact
```
