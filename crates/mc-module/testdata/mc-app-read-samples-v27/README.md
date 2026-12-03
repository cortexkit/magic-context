# mc-app-read-samples-v27

Two additive members. An app that ignores them reads every body as it read
the v26 body.

`sessions.page` adds `note_count` to every session row: how many of the
session's notes `notes.page` lists for it with any status but `dismissed`
(`notes.page {project, session, type: "session"}`). It counts session notes
only; smart notes belong to the project, not to a session. It is always
present, `0` when the session has none. `sessions.page` has no watch of its
own: keep the count fresh by watching the project (`context.watch
{projects: [id]}`) and reading the page again on a `notes {project,
session?}` notice.

`dreamer.status` adds `title` and `description` to a task whose `kind` the
module words: fixed English texts per kind, the same in every app. A task
without a `kind`, or of a kind the module has no words for, has neither.

Files that differ from [v26](../mc-app-read-samples-v26/README.md):

| File | What changed |
| --- | --- |
| `sessions-page.json` | `note_count` on both rows (`1` and `0`) |
| `sessions-page-2.json` | `note_count` on its row (`0`) |
| `fed-app-sessions-page.json` | `note_count` on its row (`1`) |
| `dreamer-status.json` | `title` and `description` on both tasks |

Every other JSON sample is copied byte for byte from v26. Of the samples
whose reads gained a member, these stay the same: `sessions-page-empty`
and `sessions-page-unknown` have no row, `dreamer-status-empty`,
`dreamer-status-unknown` and `fed-app-dreamer-status` no task, and the two
tasks of `dreamer-status-forms` no `kind`.

To regenerate the samples and sorted `SHA256SUMS`:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v27 -- --exact
```
