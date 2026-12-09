# Oh My Pi session import samples (`import-omp-v1`)

Recorded on Linux from the real `session.import` and `session.history` handlers over module serve. Files contain exact UTF-8 request and terminal frame bodies, without transport headers or pretty-printing.

- `success`: fixture `01-compaction` with a developer message and an assistant redacted-thinking block from `08-dropped` appended to the selected branch. The reply counts one dropped developer message and five imported messages.
- `imported-history`: read-back shows the compaction summary, kept blob-backed PNG, and the assistant's text without its redacted block. The developer message and abandoned branch are not placed.
- `blob-missing`, `unknown-block`, and `outside-agent`: the exact refusals for a missing image, an unsupported block, and a valid journal outside the Oh My Pi agent folders.

The recorder uses synthetic sessions and `/tmp/broca-omp-samples/home`, which it removes after recording. These captures are observations, not reusable live requests.

To record on Linux with the Oh My Pi import handler present (run the recorders serially):

```sh
nice -n 10 env CARGO_INCREMENTAL=0 cargo nextest run --locked -p broca-module-serve --features test-clock --test omp_samples --run-ignored only -E 'test(=record_import_omp)'
```

`SHA256SUMS` covers every file in this set except itself.
