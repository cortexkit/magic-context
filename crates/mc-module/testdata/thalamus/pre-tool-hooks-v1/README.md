# Checks before a tool call: a denied call and a rewritten one

Recorded on Linux from one chat on a real OpenCode 2, with stand-ins for the model, the tool's
provider and the provider of the checks, by the test
`runner::tests_opencode2_real::pre_tool::real_opencode2_a_denied_and_a_rewritten_tool_call`.
Names, prompts and commands are made up. Each pair holds the request and answer JSON bodies.

The chat's plan names the provider `rules` for the hook `pre_tool`, with the phases `mutate`
and `validate`. The model calls the tool `bash` of the provider `aft` twice, once per run, with
the same arguments.

## The first call: denied

- `transform-hook-denied-mutate`: the provider is asked for a rewrite and passes.
- `transform-hook-denied-validate`: it is asked about the final arguments and denies the call
  with a text.
- `run-tool-calls-denied`: `outcome` is `refused` and `reason` is `pre_tool_denied`.
  `dispatched_to` is absent, because the call was never sent. `args` is what the model wrote.

## The second call: rewritten

- `transform-hook-rewritten-mutate`: the provider answers with other arguments and a `note`.
- `transform-hook-rewritten-validate`: the same provider is asked with the final arguments, and
  passes.
- `run-tool-calls-rewritten`: `args` holds the arguments that ran.

## The chat

- `role-describe`: `step_hooks` lists `pre_tool`, and `ordered_hook_phases` is declared.
- `session-read` (with `include_display_facts`), `session-history`, `session-history-display`
  and `session-entries`: both calls have the arguments the model wrote. The first call's
  result is the provider's text, stored by the host as a tool error. `session-read` says
  `unanswered: denied` in the first call's `tool_times`, and `session-history-display` in the
  call's own part. The rewrite and its `note` are in none of them.
- `session-subscribe`: every frame from the session's first event. The `tool_finished` of the
  first call has `outcome: denied` and `reason: pre_tool_denied`, and that of the second
  `outcome: ok`.

`session-entries` is a call of the session's compaction provider, `magic-context`. The others
are calls of the session's owner.

`SHA256SUMS` covers every other file here. This folder doesn't change once published. A later
recording belongs in a new folder.
