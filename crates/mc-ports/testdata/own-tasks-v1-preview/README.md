# Magic Context's background work in a person's own app, preview of 29 December 2026

Written by hand: the forms are meant, the values are made up. Recordings from the real handlers
replace it. All calls go over a management route of `reserved:magic-context` to
`thalamus-harness`; no scope.

1. **`personal.task_model`: which model for this?** Send the task's name, and either `chat` (the
   `session` you know it by) or `harness`, `profile_id` and `project_id` for work on a project.
   `tried` holds the entries that failed for this piece of work. The answer is one `choice` or
   `none`. The codes of `none` are Routing's four (`inventory_incomplete`, `cost_unknown`,
   `not_runnable`, `tried_out`), and two of mine: `app_closed` and `routing_unavailable`, both
   `retryable`.
2. **`personal.task_run`: ask it.** `entry` is `provider`, `model`, `effort` if the choice had
   one, and `sign_in`, unchanged. `messages` is a short conversation that ends with a question.
   Texts only, no tools. The call answers at once.
   - `task_id` is yours. The same one with the same content never runs twice, also after a
     restart of either side.
   - The rounds of one conversation share `conversation`, the entry and the beginning of
     `messages`. Then the provider reads the long part from its cache.
3. **`personal.task_result`** waits up to `wait_ms` (25 seconds at most) and answers `running`,
   `done` or `failed`. Ask again until it isn't `running`.
4. **`personal.task_end`** when the conversation is over, also after a failure. It stops a
   question that still runs.

**`started`** is the difference that you asked for: `"no"` means that no model can have worked on
the task, so sending it again costs nothing twice. `"maybe"` is everything else.

**`cut: true`**: the answer ended at its length. Where a sign-in takes no limit (ChatGPT in
OpenCode), `max_output_tokens` isn't sent, and `cut` stays `false`.

In OpenCode a task shows up in no list of chats when it belongs to a chat. A task for a project
has an empty session named "CortexKit background work" there while it runs. It holds no text, and
it's removed at `personal.task_end`. In Pi nothing shows.

**In the first trial a task runs only while the app is open.** Runs with the app closed come
after it; nothing in these forms changes then, only `app_closed` gets rare.
