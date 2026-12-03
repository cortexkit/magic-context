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

`apps-runner-only.json` was recorded on the pre-hold build for a move that
changes only the runner, keeping both harness and session ID. The current
test compares its reads and lists to that recording byte for byte.

App recordings normalize only `as_of_ms` and process-specific watch cursors.
