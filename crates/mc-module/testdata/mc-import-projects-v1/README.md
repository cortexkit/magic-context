# `import.projects` samples

`import.projects` is a read-only operation of the `mc-import/v1` service. It
names the projects of an old Magic Context 0.49 store that still have memories
or notes to bring over. A person whose chats can't be imported yet can still
be offered those. The callers are the same as for `import.scan`: Prefrontal,
and the desktop app on this computer.

The files are complete request and reply bodies. The replies come from the
code that serves the operation, run on a made-up store, made-up chats and
folders below a temporary folder; the recorded text says `/home/anna` for that
temporary folder.

| File | What it shows |
|---|---|
| `projects.request.json` | The request. It has no parameters, and an unknown one is refused. |
| `projects.reply.json` | Two projects, the most recently used first. The first has a chat in the main checkout and one in a worktree. |
| `projects.listing_unavailable.reply.json` | The same store while the runner that lists Oh My Pi's chats doesn't answer. Its project counts in `without_folder`. |
| `projects.without_folder.reply.json` | One more project, whose only folder no longer exists. |
| `projects.store_none.reply.json` | There is no old store. |
| `projects.store_unreadable.reply.json` | There is a file, but it can't be read as an old store. |
| `projects.empty.reply.json` | A readable old store with nothing left to bring. |

## Reading a reply

- `folder` exists now, and `import.project` accepts it for this project.
- `folders` names the folders of the project's chats exactly as `import.scan`
  spells them, the most recently used first and at most 50. Some may no longer
  exist. `folder` is always among them; when no chat names it, it comes first.
- `memories` and `notes` count what a 0.49 agent could still see and no import
  has copied. `import.project` also copies archived and expired memories and
  dismissed notes, so its own counts can be higher.
- `without_folder` adds up the projects for which no folder was found.
  That doesn't mean that the folders are gone: while a listing is missing, its
  projects count here, too. Say "some projects may be missing" then.
- `truncated: true` appears only when there are more than 500 projects with a
  folder. The 500 most recently used are listed. The others are neither listed
  nor counted in `without_folder`.

## Checking and recording again

Run `sha256sum -c SHA256SUMS` in this folder. To record the replies again after
an intended change, run this at the repository root on Linux or macOS:

```sh
MC_UPDATE_IMPORT_PROJECTS_SAMPLES=1 cargo test -p mc-module --lib --locked \
  import::projects::tests::recorded_samples_match_the_serving_code
```
