# mc-app-read-samples-v36

## Memory row fields

In `memories.page` and `memories.get`, including memory search pages and federated replies, `text_changed_at` is the Unix time in milliseconds of the last recorded text change, or `null` if none is recorded; `updated_at` is when the row was last touched (a search hit moves it), and the paging order and cursor still use `updated_at`.

- [`memories-get-agent.json`](memories-get-agent.json) shows a timestamp for a memory whose text was edited.
- [`memories-get-no-history.json`](memories-get-no-history.json) and [`memories-get-dreamer.json`](memories-get-dreamer.json) show `null`: no recorded history and a metadata-only change, respectively.
- [`memories-page.json`](memories-page.json) shows both in one page, and [`fed-app-memories-get.json`](fed-app-memories-get.json) and [`fed-app-memories-page.json`](fed-app-memories-page.json) show the same field in federated rows.

See the [earlier field list](../mc-app-read-samples-v15/README.md#memoriespage-level-owner-status-category-text-cursor-limit) for other memory row fields. The [v35 memory fit samples and search rules](../mc-app-read-samples-v35/README.md) are unchanged; fit candidates are not memory rows. v36 carries forward the v35 JSON, replaying the recorded requests that return memory rows to add this field. `SHA256SUMS` pins the complete set in filename order.

To regenerate the examples and checksums from the workspace root:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test -p mc-module --lib --locked transport::app_relay_tests::samples_v36 -- --exact
```
