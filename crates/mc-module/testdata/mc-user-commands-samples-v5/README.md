# ck-mc user-command samples, version 5

Version 5 is [version 4](../mc-user-commands-samples-v4/README.md) with one
change to the answer of an archive run. Everything version 4's README says
still holds; every version 4 sample is copied byte for byte, and version 4
stays as it was tagged.

## What changed: an archive answer names what it left as it is

`<level>_memory_archive {ids}` archives the memories it may and leaves the
rest as they are. Its preview already counts those (`Already archived`,
`History can't record`). Its run answer now also names each one: after the
`Memories archived` count, one state fact per memory left as it is, in the
order the ids were sent, in the label form `dreamer_undo_run` uses for the
memories it leaves alone:

| Label | State | When |
|---|---|---|
| `Memory <id>: already archived` | `off` | The memory is not live: it is archived, or it was merged into another memory (one check, which the preview counts as `Already archived`). |
| `Memory <id>: history can't record` | `unavailable` | The memory's row holds a value undo history can't record, so archiving it could not be undone. |

The preview's counts and the answer's facts come from one list built when the
command reads the memories, so they never disagree. The list may grow; show a
fact with a label you don't know as it is.

An answer carries at most 16 facts (the user-commands contract's limit): the
count, then as many memories as fit, and when more were left as they are,
the last fact is a `More unchanged` count of the ones it had no room to name
(so 14 named and one count when 15 or more were left).

An archive that leaves nothing as it is answers exactly as before (the
version 4 samples `project-memory-archive-run.json` and
`workspace-memory-archive-run.json` are unchanged). The facts are for the
person; to reconcile a pick, an app reads the memories again (`memories.get`
or `memories.page`) after the run.

What does not change:

- An id that doesn't exist, or that belongs to another project, level or
  agent, still refuses the whole command with `not-in-subject.json`'s error,
  whose `detail.ids` lists every such id. A repeated id is still
  `invalid_params` (`args.ids`).
- `<level>_memory_delete` never names memories in its answer: it deletes
  every memory it names, or refuses the whole command.
- `<level>_memory_restore`'s answer is still its count.

All four levels (`global`, `workspace`, `project`, `agent`) share one archive
path, so the two new project samples stand for all four:

- `project-memory-archive-mixed-run.json`: one memory archived, one already
  archived, one whose history can't record.
- `project-memory-archive-capped-run.json`: one memory archived and 18
  already archived: 14 named, then `More unchanged` 4.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner::owner_commands_record_v5_samples
```

When the checkout is read-only, also set `MC_USER_COMMAND_SAMPLES_V5_DIR` to a
writable output folder, then copy the generated JSON files and `SHA256SUMS`
back here. `SHA256SUMS` covers the JSON files.
