# ck-mc user-command samples, version 9

Version 9 keeps [version 8](../mc-user-commands-samples-v8/README.md) byte
for byte and adds replies for permanent deletion. `memory-delete-*` applies
to `global_memory_delete`, `workspace_memory_delete`, `project_memory_delete`
and `agent_memory_delete`. `note-delete-*` applies to `note_delete`.

These are ordinary `commands.run` replies. Switch on `outcome`, not the
transport error code. Use app wording for each outcome; the reply has no
message field. Keep the existing preview and three-second hold-to-confirm
step before sending a run.
No approval carries over to another run.

| Outcome | What to tell the person | What the app can do |
| --- | --- | --- |
| `approval_declined` | You declined the computer's check. Nothing was deleted. | A new run can ask again. |
| `approval_expired` | The computer's check expired. Nothing was deleted. | Offer a new run. This appears only when the daemon gave no answer within the module's own wait (290 seconds). |
| `approval_unavailable` | The computer could not complete its check. | Refresh the list and preview again. This is also what a person gets who leaves the prompt unanswered: the daemon ends the prompt itself (120 seconds on screen) and the module cannot tell that apart from its other failures. It also covers a restart while the check was open, an unsupported platform, an older daemon, or an incomplete check. On Linux, if setup is missing, run `ck setup operator-prompt`. The reply does not distinguish these causes. |
| `approval_busy` | A check is already pending, or the computer is pausing checks after repeated declines. Nothing was deleted by this run. | Wait before making a new run. The reply does not distinguish the two causes or carry a wait time. |

If the app loses the reply, it can repeat the same request under the same
`request_id`. Up to six repeats can join an open check. An excess repeat
is refused with a request-level `unavailable` error without replacing the first run's answer. Once the first
run finishes, repeats replay its saved result while it is retained (24 hours).
To ask for a new check after cancellation or a busy run, make a new run with
a fresh `request_id`. `applied`, `preview_stale` and `request_conflict` keep
their meanings.

Regenerate with:

```sh
MC_UPDATE_USER_COMMAND_SAMPLES=1 cargo test -p mc-module --lib --locked owner_commands_record_v9_samples
```

For a read-only checkout, set `MC_USER_COMMAND_SAMPLES_V9_DIR` to a writable
output folder and copy the generated JSON files and `SHA256SUMS` back here.
