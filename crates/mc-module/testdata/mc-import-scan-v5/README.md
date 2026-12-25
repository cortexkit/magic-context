# `import.scan`: which projects of Magic Context 0.49 a chat belonged to

This reply has the same shape as [`mc-import-scan-v4`](../mc-import-scan-v4/README.md),
with one member more on a chat. The request is in [`mc-import-v1`](../mc-import-v1/README.md).

| File | What it shows |
|---|---|
| `scan.old_projects.reply.json` | Three chats with `old_projects`, and four without it. |

`old_projects` names the projects that the 0.49 plugin kept for the chat. Hand
the texts back, without reading them, in `old_projects` of `import.project`
for the project that the chat goes to (Agent Coordination takes them in
`import.start`). Send them together with the folder: a project named both ways
is copied once.

Why it's needed: `import.project` finds a folder's old project by the folder's
Git history of today. When somebody ran `git init` after their first chats,
made the folder new, or picked another folder for the import, that key leads
nowhere, and the project's memories would stay behind.

- A chat that ran in OpenCode 1 and OpenCode 2 can have two, that of
  OpenCode 2 first.
- The member is left out when the old store names none. Versions of Magic
  Context before this set never send it.

## Checking and recording again

Run `sha256sum -c SHA256SUMS` in this folder. To record the reply again after
an intended change, run this from the repository root on Linux, then renew
`SHA256SUMS`:

```sh
MC_UPDATE_IMPORT_SCAN_SAMPLES=1 cargo test --locked -p mc-module --test mc_import_scan
```
