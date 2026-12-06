# mc-app-read-samples-v34

`memories.page` keeps the same replies and cursors. The optional `text`
filter splits the search into words at whitespace. Every word must match the
memory's text, but the words can appear anywhere, in any order. Part of a word
matches regardless of case at all three levels (`project`, `workspace`, and
`global`). Projects and workspaces still match word forms from the full-text
index, such as `running` for `run`.

There are no search operators or wildcards. Words with no letter or digit are
ignored. If no words are left, the module refuses `text` with `invalid_params`.
Partial words are compared in Unicode lowercase, with the Turkish dotted and
dotless `i` treated as `i` (`istanbul` matches `İstanbul`). No other accent is
removed, and `ß` is not expanded to `ss`. The full-text index can still match
whole words according to its own rules.

- [`memories-page-search-partial.json`](memories-page-search-partial.json)
  finds `execute threshold` with `thresh execu`.
- [`memories-page-search-global.json`](memories-page-search-global.json)
  finds `Works in Istanbul` with `ISTAN work`.

All JSON files from [v33](../mc-app-read-samples-v33/README.md) are
byte-identical. `SHA256SUMS` pins the complete set in filename order.

To regenerate the examples and the sorted checksums:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test -p mc-module --lib --locked app_read::tests::samples_v34 -- --exact
```
