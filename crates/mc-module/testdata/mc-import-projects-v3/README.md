# `import.projects` samples

`import.projects` is a read-only operation of the `mc-import/v1` service. It
names the projects of an old Magic Context 0.49 store that still have memories
or notes to bring over, including projects whose folders are gone. A person
whose chats can't be imported can still be offered those memories. The callers
are the same as for `import.scan`: Prefrontal, and the desktop app on this
computer.

The files are complete request and reply bodies. They come from the code that
serves the operations, run on a made-up store, made-up chats and folders below a
temporary folder. The recorded text calls that temporary folder `/home/anna`:
paths below it read as `/home/anna/...`, and the `id` of the project in
`recipes` is the key `/home/anna/recipes` would have. `import.project` samples
share the same request and reply envelopes as in `mc-import-v1`.

| File | What it shows |
|---|---|
| `projects.request.json` | The request. It has no parameters, and an unknown one is refused. |
| `projects.reply.json` | Two projects with a folder, most recently used first. `maple` has a worktree folder that is gone (`missing_folders`), a folder on an unplugged drive (`unreachable_folders`), and a relative folder whose state can't be told (`folders` only). |
| `projects.listing_unavailable.reply.json` | The same store while the runner that lists Oh My Pi's chats doesn't answer. `recipes` is in `projects_without_folder` and `without_folder`, with `folders: []` because no listing names a chat folder for it. |
| `projects.without_folder.reply.json` | Two more projects with no folder: `letters`, whose folders are a gone path and a relative path (in `folders`, in neither state list), and one project no known chat names, with `folders: []` and `last_used_ms: 0`. |
| `projects.store_none.reply.json` | There is no old store. |
| `projects.store_unreadable.reply.json` | There is a file, but it can't be read as an old store. |
| `projects.empty.reply.json` | A readable old store with nothing left to bring. Both project lists are `[]`. |
| `project.old_projects.request.json` | An `import.project` request with `folders: []` and two `old_projects` ids taken from `projects_without_folder` in `projects.without_folder.reply.json`. |
| `project.old_projects.done.reply.json` | What that `import.project` did. It counts 43 project memories, as `without_folder` did before. Archived and expired memories and dismissed notes come along, too, and are not counted. (Until 1.0.0-alpha1 all copied rows were counted: this sample said 45 in `mc-import-projects-v2`.) |

## Reading a reply

- `id` is the project's key in the 0.49 store. Pass it back unchanged as an
  element of `old_projects` in `import.project`; don't read anything into its
  spelling.
- `projects` holds projects with a folder to offer, the most recently used
  first, at most 500. `folder` exists now and `import.project` accepts it for
  this project.
- `folders` names the folders of the project's chats exactly as `import.scan`
  spells them, the most recently used first and at most 50. In `projects` rows
  `folder` is always one of them; when no chat names it, it comes first.
- `projects_without_folder` holds one row for each project for which no folder
  was found, most recently used first and at most 500 (ties are broken by `id`).
  It is always written, as `[]` when empty. Its rows have the same members as
  `projects` rows except `folder`. `folders` may be empty, and `last_used_ms` is
  `0` when no chat is known.
- `memories` and `notes` count what a 0.49 agent could still see and no import
  has copied. An import into a project that was removed since doesn't count.

### Missing and unreachable folders

`missing_folders` and `unreachable_folders` are each a part of `folders` in the
same order, and are left out when empty. Each member of `folders` is in at most
one of them. Each listed folder is looked at at most once per reply (never with git):

- **Unreachable (`unreachable_folders`)**: the folder isn't there and it is
  certain that its drive isn't connected. On macOS that means the
  `/Volumes/<name>` volume root doesn't exist; on Linux that
  `/media/<user>/<name>` or `/run/media/<user>/<name>` doesn't exist; on Windows
  that the path's drive root doesn't exist.
- **Missing (`missing_folders`)**: the folder isn't there (or the path is a
  plain file, not a folder), its drive is there — including below an existing
  `/Volumes/<name>` — or it isn't on such a drive path at all.
- **In neither list**: the module can't tell that the folder is gone, or the
  folder is there. This covers a folder that exists as a folder (even one with
  a different project key today), a missing path below `/mnt` on Linux (a
  mount-point folder stays there when nothing is mounted), paths the module
  refuses to touch on disk (relative paths and network paths), and any other
  disk error such as permission denied. Only folders in a listed `folders`
  array are looked at (never folders past the 50 or 500 cuts).

The unreachable path in the samples stands for an unplugged removable drive.
On Linux its mount root `/media/anna/usb-disk` is absent; on macOS it was
recorded from an absent `/Volumes/...` volume and written in the Linux spelling
so the files are identical on both systems.

### Totals and cuts

- `without_folder` adds up `memories` and `notes` over all projects without a
  folder, including projects past the 500 in `projects_without_folder`. That
  count doesn't mean their folders are gone: while a listing is missing, its
  projects count here, too. Say "some projects may be missing" then.
- `truncated: true` appears only when `projects` or `projects_without_folder`
  held more than 500 projects and was cut to the 500 most recently used.
  Projects cut from `projects` are neither listed nor counted in
  `without_folder`. Projects cut from `projects_without_folder` still count in
  `without_folder`.

## Importing by id (`import.project`)

- `old_projects` is an optional list of `id` strings from `import.projects`.
  It may have at most 200 entries, and each must be 1 to 512 bytes long; anything
  outside that is refused with `invalid_params`. When `old_projects` is empty
  or left out it is not written in the JSON request, so a stored request digest
  from before it existed still matches.
- A Magic Context that takes `old_projects` declares the capability
  `import-old-projects/v1` in its manifest. One from before refuses the member
  with `invalid_params`.
- `folders` may be empty (`[]`) when at least one id is given. A request with
  neither is still accepted and behaves as before: it copies shared user
  memories and no project knowledge.
- Each id's project is copied into `project_id` the same way a folder's project
  is: project memories, non-session notes, primers, commits and project
  bookkeeping. **All memories of the old project come along, not only those of
  the chosen chats** — archived and expired project memories are copied too,
  just as they are for a folder import. That is why `done.memories` can be
  higher than the `memories` count in `import.projects`. Shared user memories
  are copied too and aren't duplicated when another project import already
  brought them.
- An id and a folder that lead to the same old project copy that project only
  once. An id the old store doesn't have copies nothing and is not an error.
  A folder in `folders` that is missing on this computer is still refused with
  `folder_key_unavailable`, even when ids are given.
- Repeating the same `import_id` with the same parameters replays the stored
  reply. Using the same `import_id` and `project_id` with different parameters
  (including different `old_projects`) is refused with `request_conflict`.
  Importing the same old project into a second `project_id` with a new
  `import_id` brings its rows into that project too, just as importing the same
  folder into two projects does; origins for project rows are kept per
  destination `project_id`.

## Checking and recording again

Run `sha256sum -c SHA256SUMS` in this folder. To record the files again after an
intended change, run this at the repository root on Linux or macOS:

```sh
MC_UPDATE_IMPORT_PROJECTS_SAMPLES=1 cargo test -p mc-module --lib --locked \
  import::projects::tests::recorded_samples_match_the_serving_code
```
