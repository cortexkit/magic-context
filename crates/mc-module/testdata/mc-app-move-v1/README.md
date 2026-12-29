# Offline Magic Context move, wire version 1

`preview.json` preserves the original examples. The wire
types decode them all, including chat progress that only a later implementation
can produce. `recorded.json` is the project-only implementation's output from
the real handler on synthetic stores. Status and report entries are unwrapped
from the service's `result` envelope. Refusals use the `error` envelope.

The recorder fixes the timestamps, reported file size and temporary folder so
the examples can be checked byte for byte. It exercises missing, old, full and
damaged stores, an error found while validating a private copy, both outcomes
of a second look, progress, an incomplete account, switching, and giving up.
Listed chats are never counted as brought in this implementation.

A successful give-up can include `{"kind":"project","reason":"opened","count":1}`
in `move.left`. Projects that became managed use `"reason":"managed"` instead.
Entorhinal's `not_found` means the project is already gone and is not counted.
An unmanaged project that still has a memory or note is not sent for removal;
it appears under `"kind":"project","reason":"changed_since"`.

To regenerate, set `MC_APP_MOVE_SAMPLES_OUT` to the absolute path of
`recorded.json` and run the `move_records_the_handlers_replies_and_refusals`
library test in `mc-module`. Run `shasum -a 256 README.md preview.json
recorded.json` in this directory to update `SHA256SUMS`.
