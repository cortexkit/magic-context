# Claude Code to OpenCode 2 rehearsal samples

Captured from `real_harness_move_opencode_to_claude_and_abort` on Linux, using OpenCode 2.4.3 and Claude Code 2.1.332 with loopback model servers. These are synthetic messages, not an installed agent's history. Filesystem paths are replaced with `/synthetic-thalamus`; identifiers are retained so the records can be compared.

- `move-list.json` is the complete `ck-mc move-in` request for the newly imported OpenCode 2 head.
- `wire/` contains the translate and abort requests, replies and adoption refusals.
- `apps/` contains frozen-source reads and send refusals, a destination page, an accepted destination send, and the message array from the first OpenCode request.

The OpenCode request contains the configured system message, the installed summary, the newest answer from Claude Code with its original part number, and the new prompt with the next part number. It contains no older conversation messages.
