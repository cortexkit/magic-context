# mc-app-read-samples-v41

A workspace's memories are read like a project's: `memories.stats` and
`memories.page` with `"level": "workspace"` and the workspace's id as `owner`.
The module has answered these reads since they exist; this set records them.

What a workspace's reply leaves out:

- `memories.stats` has no `memory_packs`, because a memory pack is chosen for
  a project.
- A row of `memories.page` has no `embedded`.
- An id without memories, also one that nobody has, answers an empty page and
  zero counts. It isn't refused as an unknown project is.

A watch hears of a workspace's memories only when `workspaces` names it.

| File | Request and reply |
| --- | --- |
| [`memories-stats-workspace.json`](memories-stats-workspace.json) | Counts by category, with one archived memory. |
| [`memories-page-workspace.json`](memories-page-workspace.json) | The first page of two memories, with `next`. |
| [`memories-page-workspace-2.json`](memories-page-workspace-2.json) | The last page, without `next`. |
| [`memories-page-workspace-search.json`](memories-page-workspace-search.json) | A search with `status: "all"` that finds the archived memory. |
| [`memories-page-workspace-empty.json`](memories-page-workspace-empty.json) | An id that nobody has. |
| [`watch-workspace-memories.json`](watch-workspace-memories.json) | The notice after a change, for a watch that names the workspace. |

All [v40](../mc-app-read-samples-v40/README.md) JSON samples are carried forward
byte for byte. `SHA256SUMS` pins the complete set in filename order.

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::samples_v41_tests::samples_v41_workspace_memories -- --exact
```
