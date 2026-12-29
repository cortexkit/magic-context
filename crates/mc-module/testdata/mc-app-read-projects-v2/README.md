# Projects that still have memories or notes

`projects.list {}` lists the projects with memories or notes on this computer,
newest change first. Each row has a `project` ID, memory counts by status,
a `notes` count, and `changed_at` in milliseconds since the Unix epoch.

- `unmanaged: true` means the row belongs to someone's own project on this
  computer, outside the managed project list. `folder` is its registered
  local path. The path does not promise that the folder still exists on disk.
  Show it as a personal project, not a removed project.
- Managed rows and rows not identified as personal have neither `unmanaged`
  nor `folder`. Missing fields do not by themselves mean the project was
  removed. Compare these IDs with the managed projects the app knows about.
- `unmanaged_unchecked: true` on the reply means project classification did
  not finish. Counts and positively identified personal projects still come
  back. Keep the unmarked projects visible, but do not label an unmatched ID
  as removed or offer to delete its leftovers. When the flag is absent,
  classification finished for all the listed IDs.

`projects-list.json` shows a managed project, a personal project, and the
leftovers of a removed project. `projects-list-unchecked.json` shows the same
list without a usable answer for one ID. The samples show the request and the
response body inside the wire `result`.

The two `leftovers-*-unmanaged.json` examples show why the app's list is not
permission to delete. The module checks the registry again when previewing
or running `project_leftovers_delete`. A personal project gets a
`project_exists` refusal even when its folder has disappeared. Nothing is
deleted or sent for confirmation. A resumed deletion checks the registry
again too.
