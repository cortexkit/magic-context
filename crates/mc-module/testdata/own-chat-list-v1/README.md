# A person's own chat as a list

Magic Context uses `personal.chat_list` to move its old data before the app
opens the chat in CortexKit. The app keeps the chat. The module reads its
store and puts the message entries and part numbers in the index that
`session.entries` will use after the switch.

`source` is the harness, session, and optional store location returned by
`import.list_sources`. `tag_floor` is the old plugin's highest number. The
new numbers start above it at the first message. `parts_from` includes its
message and all later ones in detail; earlier messages have only `entry`
and `mid`. Pi messages always include their `pi` descriptor. `numbers_before`
is the highest number given before `parts_from`. Pi lists a tool result as
its own entry, while its content belongs to the earlier call and takes no
standalone part number.

Read the sealed file with `harness_move.list_page`. Passing the same
`known_version`, floor and starting message returns `unchanged`. A new list
replaces the preceding file. An unsuccessful read at the same floor leaves
the preceding file available. Changing the floor of an unopened chat retires
the previous file as soon as the index is reset, even if the new list fails.
When the app removes the end of a chat or follows another branch, retained
messages keep their entries and numbers. New messages take the next free
positions. An opened chat keeps its numbers.

`personal.chat_list_drop` takes `sessions`, a list of up to 1,000 `own-…`
session IDs. Unknown or removed sessions appear in `dropped`; opened chats
appear in `kept` with `reason: "already_open"`.

These examples are recorded with synthetic chats. Source paths and opaque
session, list and version IDs are normalized to fixed sample values. List
bytes, message and part numbers, checksums and page contents come from the
handlers. Re-record with `THALAMUS_TEST_OWN_CHAT_LIST_V1_DIR` set to an output
directory when running `own_chat_list_records_its_wire_examples`.
