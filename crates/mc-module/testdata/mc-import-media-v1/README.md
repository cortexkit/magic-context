# `mc-import/v1` missing OpenCode media sample

`scan.reply.json` is the compact `import.scan` reply body, without a final
newline. The test `opencode_media_listing_regenerates_scan_sample` replays
Thalamus's recorded `media-list.reply.json` for OpenCode 2, with empty Pi and
Model Runner listings and no legacy store. The runner recording uses synthetic
source rows.

The OpenCode 2 chat has an attachment pointer but no media blob. Desktop sees
`importable: false`, `reason: "unsupported"` and `code: "opencode_media_blob"`.
The runner's `unsupported.entry` identifies the message; `import.scan` does not
include that entry ID in its reply. `SHA256SUMS` covers the reply bytes.
