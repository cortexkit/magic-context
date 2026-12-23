# thalamus-switch-calls-v1

One synthetic chat switches from OpenCode 2 to Claude Code and back, by the contract's calls
(llm-runner 9.29 and 9.31), with the real programs (OpenCode 2.6.7, Claude Code 2.1.357) and a
stand-in model. Its closed messages stay in sealed files. Recorded from Thalamus's private
branch `next-1225`; the commit is in `COMMIT`. Nothing of it runs anywhere yet.

- `there-and-back/`: the chat's view cuts after the border, as usual.
- `without-a-marker/`: the view cuts between two prompts that Claude Code holds as one message, so
  nothing after the border is covered.
- `to-antigravity/`: the same chat goes to Antigravity (1.6.1), one way.

Each file is one call, in order: `{route: {harness, session}, request, answer}`.
`answer` is `{result}` or `{error: {code, message, detail}}`.

| Files | Reader |
|---|---|
| `harness_move.*`, `session.install_view`, `harness.host_start`, `sealed_history.leave`, `session.adopt`, `session.send` (refused `session_left` on the old session) | Agent Coordination |
| `harness_move.list_page`, `session.entries` on both sides of the border, `session.applied_view`, `provider-got.json` (every call Thalamus made to the memory module, Setup included) | Magic Context |
| `session.read` before the switch (OpenCode's row shape), after it and after the way back (`row_shape: "broca"`), `session.media_read` of an old photo | Chat Views |

In the old messages: a photo in a prompt, a tool call that was refused, reasoning, and messages
without any of these.
