# Security

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub. On this repository's
**Security** tab, choose
[Report a vulnerability](https://github.com/cortexkit/magic-context/security/advisories/new).
Don't open a public issue, pull request or discussion for a vulnerability that
isn't fixed yet.

Include the version of Magic Context, the host (OpenCode, Pi or Oh My Pi), the
platform, the steps to reproduce it and what an attacker gains. Remove keys, tokens and private conversation text from logs and
examples.

## What Magic Context stores and sends

Magic Context runs inside your coding agent, with your user account's rights.

- **Stored on your computer:** summaries of your conversations, project
  memories, notes, a search index and a copy of each chat's last good request,
  in `~/.local/share/cortexkit/magic-context/`. Files and folders there are
  readable only by you unless you switch that off
  (`storage.enforce_private_permissions`). They aren't encrypted, so protect
  the computer's disk.
- **Sent to AI providers:** the historian and the dreamer send conversation
  text and memories to the models you chose for them. Embeddings are made on
  your computer by default. If you set a remote endpoint for embeddings or
  reranking, the text to embed or rank goes there.
- **Logs and `doctor` reports:** keys, tokens and passwords are replaced before
  a line is written. The replacement works by patterns and can miss an unusual
  form, so read a report before you post it.

## What it defends

- **Settings from a repository you cloned.** Project settings are untrusted.
  They can't read environment variables or files, change the historian's model,
  replace the prompts, permissions or tools of background agents, send text to
  another embedding or reranking service, or loosen file permissions. They can
  choose the model and the schedule of the dreamer.
- **Background agents.** The historian and the dreamer can't edit files, run
  shell commands or open web addresses. One dreamer task updates `ARCHITECTURE.md` and `STRUCTURE.md`
  in your project; Magic Context writes those files itself, and the task is off
  by default.
- **Memories of other projects.** A project sees only its own memories, unless
  you put projects into a workspace. A workspace shares only the categories you
  choose.

## What it doesn't defend

- Programs and other plugins that run as the same user can read the same files.
- Text in your conversations and repositories can try to influence a model. A
  memory or a summary may repeat such text; it carries no extra rights.

Report problems in OpenCode, Pi or Oh My Pi itself to those projects.
