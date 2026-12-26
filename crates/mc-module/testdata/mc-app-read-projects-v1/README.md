# Projects with memories or notes on this computer

`projects.list` names every project that has a memory or a note in Magic
Context's store, the one changed last first. When a person removes a project,
its memories and notes stay here, and then only this list still names it.

- **Which ones were removed:** Magic Context doesn't know. Compare the list with
  the projects that exist, and do that only when you could read those: with an
  empty list of your own, every project would look removed.
- **`memories`** counts by status, as `memories.stats` does. Archived ones are
  still here.
- **`notes`** counts what `notes.page` lists for the project, whatever its status.
- **`changed_at`** is the time of the last change of a memory or a note, in
  milliseconds.
- **There's no name.** Magic Context never had one.

For a project from this list, `memories.stats`, `memories.page`, `memories.get`,
`notes.page` and the commands that archive or delete memories and notes answer
as they do for any other project.

| File | The read |
| --- | --- |
| [`projects-list.json`](projects-list.json) | One project with a note alone, one that was removed, one that exists |

`SHA256SUMS` pins the answer. To record it again:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::projects_tests::every_project
```
