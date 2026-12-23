# thalamus-switch-calls-v2

Synthetic chats switch between harnesses by the contract's calls (llm-runner 9.29 and 9.31), with
the real programs (OpenCode 2.6.7, Claude Code 2.1.357, Antigravity 1.6.1) and a stand-in model.
Their closed messages stay in sealed files. Recorded from the code of the update for the evening
of 23 December; the commit is in `COMMIT` (it's a private one, its code is the update's).

- `there-and-back/`: OpenCode to Claude Code and back. The newest turns have everything that can
  stand beside a message.
- `without-a-marker/`: the view cuts between two prompts that Claude Code holds as one message.
- `from-claude-code/`: a chat that began on Claude Code goes to OpenCode and back.
- `to-antigravity/`: the first chat goes to Antigravity, one way.

Each file is one call, in order: `{route: {harness, session}, request, answer}`.
`answer` is `{result}` or `{error: {code, message, detail}}`.

## What's new since v1

The messages **in use** keep what stands beside them after the switch and after the way back:
times, run and its end, sender, `client_message_id`, the `notice` mark, tool times and call keys
(with `call_carrier`), rich UI stamps, the reply method, and notices that went out with a tool
result. `speaks_for` and `keep` travel too, but no message here has them.

| Compare in `there-and-back/` | Before | On Claude Code | Back on OpenCode |
|---|---|---|---|
| messages in use, `session.read` with all facts | 002 | 014 | 033, 034 |
| the same as display rows, `session.history` | 003 | 015 | 035 |
| the whole chat, first page and second | 000, 001 | 016, 017 | 040, 041, 042 |
| what the memory module reads | | 018, 019, 020 | 036, 037, 038 |
| an old photo | | 021 | 043 |

Known differences, on purpose: `time` is each harness's own clock (use `created_at`,
`completed_at` and `written_at`); Claude Code stores a call's result as a message of its own, so
one OpenCode message can be several there; `part_orders` are left out where a message was divided.
Folder names were replaced.
