# A chat of the Pi plugin 0.49.172, as it is imported

Written by real Pi 0.87.1 with the released plugin on 26 December 2026. The
model was a stand-in and every word is invented.

- `install.json` and `list.json`: what Third-Party Harnesses (`f22c4af4f`)
  answered to `import.install` and listed for the installed chat: 61 messages,
  the parts numbered 41 to 100.
- `old-store.sql`: the chat's rows in the plugin's store (schema 95), without
  the original texts of its dropped parts. It has two summaries, of the messages
  1 to 21 and 22 to 45, and 59 numbered parts. The store's triggers have made
  the chat's `session_meta` row by the time it is inserted, so that row replaces
  theirs.

Pi's compaction markers and status lines are in the session file and not in the
list: they are no messages, and the plugin counted none of them.

`SHA256SUMS` pins the files.
