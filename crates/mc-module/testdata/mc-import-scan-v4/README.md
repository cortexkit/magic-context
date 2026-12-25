# `import.scan`: counting chats that only OpenCode 1 has

These replies have the same shape as [`mc-import-scan-v3`](../mc-import-scan-v3/README.md).
The request is in [`mc-import-v1`](../mc-import-v1/README.md).

| File | What it shows |
|---|---|
| `scan.reply.json` | All three programs list their chats. |
| `scan.opencode2_unavailable.reply.json` | OpenCode's listing is unavailable, but Pi and Oh My Pi still list their chats. |
| `scan.opencode1_only.reply.json` | Only OpenCode 1 has opened the database. Two chats still need conversion and there are no chats to pick. |
| `scan.opencode1_listed.reply.json` | Only OpenCode 1 has opened the database, and [Thalamus lists three chats](../thalamus-import-opencode1-v1/list-sources.reply.json). A fourth was deleted in OpenCode. The plugin still has its history, but there are no chats left to convert. |

`opencode1_chats` counts chats that still exist in OpenCode 1, have not been
converted to OpenCode 2, and are not named by any listing. Child chats, known
subagents and sessions the plugin reserves for background runs do not count.
A chat doesn't need old plugin history to count, but if there is no old plugin
store, there is nothing to migrate and the count is zero. No OpenCode database
also gives zero. If the old plugin store is present but the OpenCode database
can't be found or read, the count is `null`.

## Checking and recording again

Run `sha256sum -c SHA256SUMS` in this folder. To record the replies again
after an intended change, run this from the repository root on Linux, then
renew `SHA256SUMS`:

```sh
MC_UPDATE_IMPORT_SCAN_SAMPLES=1 cargo test --locked -p mc-module --test mc_import_scan
```
