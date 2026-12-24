# mc-agent-data-archive-v1.2

JSON bodies ck-mc's `agent-data/v1` participant accepts or produces when an
agent is archived to a file and restored from it, using
`cortexkit-role-agent-data` 0.4.2, from a ck-mc whose `context.db` is at
schema version 116. They are recorded from the real handlers in process,
with disposable stores and stand-ins for Entorhinal and Engram's session
door, and a test checks every file against those handlers on each run.

Each JSON file is one message. Requests contain `method` and `params`.
Successful reply bodies are shown bare; on the wire each one travels inside
`{"result": <body>}`. Refusal bodies are the ERROR frame's body: `code`,
`message` and, where applicable, `detail`. Keys are sorted; the only
presentation changes are indentation and a final newline. Every id, session
and timestamp is synthetic.

A restore uses its own `cutId`. `import`, `activate` and `abort` also carry
`sourceCutId`, the cut the archive file was sealed under; `diverged` never
does. Without `sourceCutId` every request and reply is byte-identical to a
plain move's (`mc-agent-data-samples-v4`).

## Changes from the published set

This set follows `mc-agent-data-archive-v1` (published as v1.1), recorded
from the same handlers after the store moved to version 115. Four bodies
differ; every other body is byte-identical:

- `service-describe-formats-reply.json` and
  `service-describe-formats-broca-only-reply.json`: `formats.writes` names
  `context.db/115`, and `formats.reads` lists `context.db/113`,
  `context.db/114` and `context.db/115`.
- `restore-import-incompatible-version-refusal.json`: `required` names
  `context.db/115`, and the message says this ck-mc is at version 115.
- `restore-import-reply.json`: the snapshot's `digest`, since the snapshot
  now records store version 115.

## One setup

Every file describes the same computer: a ck-mc whose `context.db` is at
store version 115, on which both session runners, `broca` and
`thalamus-harness`, are ready, verified `agent-data/v1` participants. The
main describe sample therefore declares all five ref kinds, and every ref
kind a request of this set names (`pi-session`) appears in that reply's
`ref_kinds` and in its `formats.writes`. A test checks this on each run.
The one file recorded under another setup is
`service-describe-formats-broca-only-reply.json`, named so.

## Files

- `service-describe-formats`: `describe` with both runners ready. It
  declares `broca-session`, `opencode2-session`, `pi-session`,
  `claude-code-session` and `antigravity-session`. `formats.writes` names, for every declared ref
  kind, the snapshot format this build writes,
  `mc-agent-data-session/1+context.db/115`. `formats.reads` lists every
  store version from the oldest this build can install to its own: 113,
  114 and 115, since neither migration 114 nor 115 changed a table a move
  carries. A `describe` that declares no ref kind sends no `formats`.
- `service-describe-formats-broca-only`: the same `describe` when only
  `broca` is ready, as on a Mac that runs no THALAMUS harness. It declares
  only `broca-session`, with one `formats.writes` entry. ck-mc declares a
  ref kind only while the runner that owns it is a ready participant,
  because that runner moves the session's transcript: a kind declared
  without it would let a session move or restore with Magic Context's rows
  and no transcript.
- `archive-release`: `release` of an exported cut to an archive file. The
  sessions stay here, hidden, and are refused `session_moved` with the
  archive id.
- `restore-diverged`: `diverged` under the restore's cut on the Mac that
  archived the agent: the hidden copy is at the cut.
- `restore-import`: `import` of the file's snapshot, naming `sourceCutId`.
- `restore-import-id-reused` (request and refusal): the same restore's
  `import` repeated with another `sourceCutId`. Dropping `sourceCutId` on a
  repeat is refused the same way.
- `restore-activate`: `activate`, which replaces the hidden rows with the
  file's, removes the archive's tombstone and serves the session again.
- `restore-abort-after-activate` (request and refusal): `abort` after the
  restore's `activate` is refused `invalid_state`; an install once begun is
  finished, never undone.
- `restore-abort`: `abort` before activation, on a Mac that never held the
  agent. It removes the staged snapshot and nothing else.
- `restore-import-incompatible-version` (request and refusal): a file whose
  snapshot was read at store version 112, which this build cannot install.

`SHA256SUMS` pins every file in this folder, this README included, in
`sha256sum` format. To regenerate after an intended change, run the two
producing tests (`agent_data_archive_samples_v1_describe` and
`agent_data_archive_samples_v1_restore`) one at a time with
`MC_REGENERATE_AGENT_DATA_SAMPLES=1`. The check that every request's ref
kind is declared is `agent_data_archive_samples_v1_request_ref_kinds_are_declared`.
