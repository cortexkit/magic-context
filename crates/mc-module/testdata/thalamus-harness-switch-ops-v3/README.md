# Harness switch operation bodies, v3

One recording of every harness-switch body, replacing v1 (Thalamus as the move
source, Magic Context reading the move list) and v2 (Model Runner as the
destination). It was recorded from the tree that became commit
`7e82b7df89268c5165a412ce7c1a6f826f6e5e8a` (later changes there touch only comments).

## What changed from v1 and v2

- `list-page.reply.json` and `list-page-last.reply.json`: `harness_move.list_page`
  is served on the old chat's compaction-runner route, where a successful answer is
  the bare answer object `{list_id, offset, data_base64, next_offset}` with no
  `result` envelope (`cortexkit-role-compaction` W1.1, W5.8). Every other success in
  this set still wraps its answer in `result`: those operations are prefrontal's and
  go over its llm-runner route.
- `list-forbidden.reply.json`: a `list_page` caller that isn't the session's
  compaction provider gets `compaction_not_permitted` (reason `provider_mismatch`),
  the route's own refusal, instead of `caller_forbidden`.
- `fold-and-drop-opencode2-export.json`: the Claude Code converter now writes
  OpenCode 2's own export shape for Model Runner, exactly `info` and `messages`,
  with no top-level `location`.

Everything else matches v1 and v2 except values each recording draws fresh: list ids
(and the `list_id` in the list-page requests), cut ids, and temporary file paths.

The earlier READMEs follow unchanged for the field-level notes.

---

# Harness switch operation bodies, v1

These are synthetic session-management request and reply bodies. Each
`*.request.json` has a corresponding `*.reply.json`. A successful reply wraps
the operation's answer in `result`; a refusal is an error body with `code`,
`message`, and optional `detail`. There are no frame headers in these files.
The capture uses the harness-move operation handlers and the same JSON envelopes
as the wire dispatcher. `SOURCE_REVISION` identifies the recorded source.

Prefrontal uses `harness_move.freeze`, `translate`, `install_view` and `abort`
on the old chat's session route. The `freeze-busy` reply means work accepted
before the freeze is still finishing. `send-during-freeze` shows the retryable
refusal the old chat gives to a new send. Magic Context uses `list_page` on that
same route, as the provider named in the chat's plan.

`start-before-view` is a destination `harness.host_start` refusal. The app move
can't start the new chat until its first view is durable. The refusal is
`session_moving`; the controller retries the start after installing the view.

`list-page` and `list-page-last` cover the move described in `translate.reply.json`.
Concatenate their decoded `data_base64` values in `offset` order. The resulting
bytes are the unmodified Magic Context `move-in` request; `list.bytes` and
`list.sha256` in the translate reply describe those bytes, not the page bodies.
Other captures can come from independent moves and need not share a list id.

Verify the captured files with `sha256sum -c SHA256SUMS` from this directory.

---

# Harness switch operation bodies, v2: Model Runner destination

These are synthetic session-management bodies, without frame headers. Each
`*.request.json` has a corresponding `*.reply.json`. A success wraps the
operation's answer in `result`; a refusal is the error body. The captures use
the app operation handlers with a synthetic OpenCode 2 head.

Prefrontal freezes the old chat and calls `harness_move.translate` with
`to: "broca"` on that chat's route. `through_mid` is the newest summarized
source message; translation checks that it is still the newest indexed message
and ends the chat with a standalone text answer. Prefrontal binds Model Runner's
route separately. It does not send `session_name` to Thalamus.

Pass the following members from the translation's `result` into Model Runner's
`session.import` unchanged:

| Translate reply | Import request |
|---|---|
| `source` | `params.source` |
| `source_map` | `params.move_list.source_map` |
| `tag_floor` | `params.tag_floor` |

`source.harness` is the export format (`opencode2`) for both source harnesses.
`source.session` is the export's `info.id`; the sidecar's `source` names the
actual old chat. The file references are just the import members: no `bytes`
or `newest` is added. The remaining import members, including `import_id` and
the move-list reader, model and preset, come from Prefrontal. The sample paths
were under the test import root. For replay, write the raw export and sidecar
under Model Runner's `import-sources` directory and change only their paths.
The two `sha256` values are digests of the files' bytes, not their names.

`broca-opencode2-export.json` and `broca-source-map.json` are the files named
by `broca-translate.reply.json`. The separate `fold-and-drop-*` pair is from
the Claude Code converter fixture. The first assistant carries a tool result
from an older, folded journal entry. The indexed row without a conversation
message appears as an `idle` placeholder with its own sidecar row; Model Runner
drops it from the imported conversation while sealing the source row with no
destination entry. No new Thalamus move list or view handoff is created.

`list_page` and `install_view` on the old chat refuse with
`harness_move_served_by_destination`. Model Runner serves the list and installs
the first view. Before Magic Context moves memory, Prefrontal can release the
Model Runner import, if it exists, and call Thalamus `abort` to remove both
files and lift the hold. After Magic Context's move succeeds, Prefrontal never
calls `abort`: Thalamus does not observe the external move or view install.
Prefrontal finishes the switch, or keeps the agent held and reports the failure.

Verify the captured files with `sha256sum -c SHA256SUMS` from this directory.
