# Offline Magic Context move, wire version 1, second recording

New since the first recording (`mc-app-move-v1`): when the old settings had Magic
Context off, or only its compaction, the report's `settings` carry that choice
as `own_chats.manage` (`settings.legacy_conflict`). Everything else is the same.

`preview.json` preserves the original examples. `recorded.json` is the real
handler's output on synthetic stores, including an in-place chat copy and a
chat the new plugin already opened. Status and report entries are unwrapped
from the service's `result` envelope. Refusals use the `error` envelope.

The recorder fixes the timestamps, reported file size and temporary folder so
the examples can be checked byte for byte. It exercises missing, old, full and
damaged stores, an error found while validating a private copy, both outcomes
of a second look, progress, an incomplete account, switching, and giving up.
A second look always answers `running`: an app can undo messages without
writing the old database. Once the comparison finishes, `status` shows
`ready`. Its `checked_at_ms` is present only when the old store and all move
units were unchanged. The first `ready` and a recheck that found work have
no timestamp. Check again in either case; `switched` requires a timestamp,
and each new `look_again` clears it. Chat and message progress advance with
each finished eligible chat, even if the runner refuses it; the final account
distinguishes what moved from what stayed behind. Report entries for unreadable
chats can include `detail_code`, for example `list_mismatch`.
Summaries of messages no longer in the chat are left as `not_in_chat`. A
note's text still comes across if an anchor is missing: the copier clears
only the anchor it cannot place.

`app_move.went_back` returns the move in state `went_back` with
`went_back_at_ms`, unchanged on repeats, or `{"move":null}` without a move ID.
`not_switched` means the move's data is not yet in use. Whether or not a later
`start` sets `after_switch`, it keeps chats already used in CortexKit
(`moved_before`) and brings over their new session notes without links to old
messages. It can replace an unopened copy if the old chat changed. A memory,
project note, or primer changed on both sides stays as it is in CortexKit and
is reported as `changed_in_both`. When only CortexKit edited a surviving copy,
it is counted as brought, not left behind.

A successful give-up can include `{"kind":"chat","reason":"opened","count":1}`
in `move.left` for a chat that had its own Setup. The project service reports
opened or managed projects separately under `"kind":"project"`.
Entorhinal's `not_found` means the project is already gone and is not counted.
An unmanaged project that still has a memory or note is not sent for removal;
it appears under `"kind":"project","reason":"changed_since"`.

`app_move.settings` reads the person's old settings without changing files or
stores. Omit `move_id` for the user's settings alone; a `ready` or `switched`
move can also supply project choices. If the report names projects, the sibling
`projects` array maps their IDs to the folders recorded by the move. An unreadable
project file is omitted and appears as `project`/`no_counterpart` in `choices.left`:
there were no settings that could be carried over from that file. No key,
token, or `{env:…}` or `{file:…}` reference is returned; a vault entry's name can
appear as a structured reference in `report.settings`.
Without a shared file, each requested app uses its own legacy file; shared
conflicts appear in `report.left`, with the more restrictive value in the
required `manages` and `summaries` fields.

To regenerate, set `MC_APP_MOVE_SAMPLES_OUT` to the absolute path of
`recorded.json` and run the `move_records_the_handlers_replies_and_refusals`
library test in `mc-module`. Run `shasum -a 256 README.md preview.json
recorded.json` in this directory to update `SHA256SUMS`.
