# Same-computer moves

`apps-same-id.json` and `apps-translated-id.json` are byte-for-byte records of
the app behavior before the module refused old names. Fresh recordings are
no longer compared against them. Both runs change harness and session name;
"same-id" means the move kept **message** IDs.

`apps-same-id-local-holds.json` and `apps-translated-id-local-holds.json`
record the corresponding runs with local holds. An offline move does not
notify a live watch by itself. Destination Setup removes the source from
`sessions.page`, its reads begin returning `session_moved`, and the existing
watch gets one change notification. Each recording also moves
`claude-code/app-target` to `opencode2/app-return` and captures the refusal
from a cold restart and from the earliest name after Setup.

`apps-runner-only.json` records a host import that keeps both harness and
session ID. Its list has no source runner entries. The current test compares
its reads and lists to that recording byte for byte.

App recordings normalize only `as_of_ms` and process-specific watch cursors.

At schema 122, the expected current-build outputs are pinned in
`quiet-operations.sha256` (whole context and session stores),
`same-id-bytes.sha256` and `legacy-resume.sha256` (projected rows and replies).
They account for the three removal tables and the review issuer column of
schema 120, for the `chat_storage_names` table of schema 121 and for the
`session_moved_numbers` table of schema 122.
`cross-schema-122.txt` pins only the replies, journal hashes and install
records that embed the new snapshot, and the table with the chat's numbers; the rest still uses the original cross-move witness.
