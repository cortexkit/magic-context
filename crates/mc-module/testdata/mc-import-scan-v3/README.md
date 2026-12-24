# `import.scan`: each program by itself

Replies of `import.scan` with the members `listings.harnesses` and, on a chat,
`writer_version`. The request and everything else are as in [`mc-import-v1`](../mc-import-v1/README.md).

| File | What it shows |
|---|---|
| `scan.reply.json` | All three programs list their chats. |
| `scan.opencode2_unavailable.reply.json` | OpenCode 2's chats can't be listed right now. Those of Pi and Oh My Pi are there. |
| `scan.opencode1_only.reply.json` | A computer where OpenCode never was version 2: no chat to pick, two chats that only OpenCode 1 has. |

## Reading a reply

- `listings.harnesses` names each program as a chat's `harness` does:
  `opencode2`, `pi`, `oh-my-pi`. Replies of older versions don't have it.
- `listings.thalamus` is `ok` only when `opencode2` and `pi` both are, and
  `listings.model_runner` says the same as `oh-my-pi`. Where `harnesses` is
  there, go by it.
- `unavailable` means that the listing couldn't be read this time. `next` stays
  there then, and a later page shows the missing chats, once each. A program
  that isn't installed is `ok`, without chats.
- `opencode1_chats` is a number also when OpenCode 1's database is the only
  one. It is `null` when it can't be told which chats OpenCode 2 has converted.

- `writer_version` is the release of the chat's program that wrote it, where
  that is known. One that begins with `1.` is a chat of OpenCode 1.

## Checking and recording again

Run `sha256sum -c SHA256SUMS` in this folder. To record the replies again after
an intended change, run this at the repository root on Linux or macOS, then
renew `SHA256SUMS`:

```sh
MC_UPDATE_IMPORT_SCAN_SAMPLES=1 cargo test -p mc-module --test mc_import_scan --locked
```
