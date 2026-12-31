# Background work in a person's own app

These are synthetic wire requests and replies from the module with a stand-in app and
Routing service. The recorder replaces generated chat, profile and sign-in IDs with
fixed fixture IDs; it keeps the request and response fields as the handlers sent them.
No real account, saved chat or provider is used.

Magic Context sends these questions to the unscoped management surface. Every
question names a personal chat. `task_model`
selects a model; `task_run` accepts a text-only question; `task_result` polls for its
answer; `task_end` ends the conversation and removes the results. The failure and
refusal files distinguish a failed task result from a refused management request.

Run the check with `cargo test --locked -p thalamus-harness-module --features test-support the_own_task_wire_recordings_match`.
To record a separate copy, set `THALAMUS_RECORD_OWN_TASKS_DIR` to a writable output
directory. A change to this published set should instead be recorded as a new version.
