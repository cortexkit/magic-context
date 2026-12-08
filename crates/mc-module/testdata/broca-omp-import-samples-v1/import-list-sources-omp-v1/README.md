# Oh My Pi source discovery samples (`import-list-sources-omp-v1`)

Recorded on Linux from the `import.list_sources` handler over a real module serve connection bound to the `magic-context` management principal. Files contain exact UTF-8 request and terminal frame bodies, without transport headers or pretty-printing.

- `page-01`: a supported chat, a `maybe` subagent, a chat refused for an unknown block, and a `header_invalid` file. `next_after` names the last file.
- `page-02`: the request uses that cursor exclusively and the reply has the final supported chat, with no `next_after`.

All paths and session ids are synthetic. The recorder copies Oh My Pi 19.4.9 fixtures to `/tmp/broca-omp-samples/home` and removes its fixture tree on exit. These captures are observations, not reusable live requests.

To record on Linux with the Oh My Pi import and discovery handlers present (run the recorders serially):

```sh
nice -n 10 env CARGO_INCREMENTAL=0 cargo nextest run --locked -p broca-module-serve --features test-clock --test omp_samples --run-ignored only -E 'test(=record_import_list_sources_omp)'
```

`SHA256SUMS` covers every file in this set except itself.
